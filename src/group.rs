//! Join writes that wait for each other into one commit. Every commit takes several
//! requests to storage, one after another, however many documents it holds.
use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, PoisonError},
};

use arrow_array::{BooleanArray, Int64Array, RecordBatch, StringArray};
use arrow_select::filter::filter_record_batch;
use futures::TryStreamExt;
use lancedb::{
    Table,
    expr::{col, is_in, lit},
    query::{ExecutableQuery, QueryBase, Select},
};
use tokio::sync::oneshot;

use crate::{
    columns::{DOC_KEY, REVISION},
    error::{Error, Result},
    model::{MAX_BATCH, WriteStats},
    search::column,
};

/// A commit holds its rows in memory. A single request can be larger.
const MAX_BYTES: usize = 8 << 20;

type Reply = oneshot::Sender<Result<WriteStats>>;

/// Prepared requests that wait for the writer of their index.
#[derive(Default)]
pub(crate) struct Queue(Mutex<VecDeque<(RecordBatch, Reply)>>);

impl Queue {
    pub fn push(&self, batch: RecordBatch) -> oneshot::Receiver<Result<WriteStats>> {
        let (reply, result) = oneshot::channel();
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.push_back((batch, reply));
        result
    }

    /// The oldest requests, as many as fit into one commit.
    pub fn take(&self) -> (Vec<RecordBatch>, Vec<Reply>) {
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut rows, mut bytes) = (0, 0);
        let mut group = (Vec::new(), Vec::new());
        while let Some((batch, _)) = waiting.front() {
            rows += batch.num_rows();
            bytes += batch.get_array_memory_size();
            if !group.0.is_empty() && (rows > MAX_BATCH || bytes > MAX_BYTES) {
                break;
            }
            let (batch, reply) = waiting.pop_front().expect("checked above");
            // Nobody waits for the answer if the caller gave up.
            if !reply.is_closed() {
                group.0.push(batch);
                group.1.push(reply);
            }
        }
        group
    }
}

/// What a group of requests changes if they run one after another.
pub(crate) struct Plan {
    /// Rows to write per request. A row that a later one replaces is not among them.
    keep: Vec<Vec<bool>>,
    /// Changed documents per request.
    pub applied: Vec<u64>,
    /// The version that each changed document ends up with.
    pub versions: HashMap<String, i64>,
}

impl Plan {
    pub fn new(group: &[RecordBatch], stored: &HashMap<String, i64>) -> Result<Self> {
        let mut plan = Self {
            keep: Vec::with_capacity(group.len()),
            applied: Vec::with_capacity(group.len()),
            versions: HashMap::new(),
        };
        let mut places = HashMap::new();
        for (request, batch) in group.iter().enumerate() {
            let keys = column::<StringArray>(batch, DOC_KEY)?;
            let versions = column::<Int64Array>(batch, REVISION)?;
            plan.keep.push(vec![false; batch.num_rows()]);
            plan.applied.push(0);
            for (row, &version) in versions.values().iter().enumerate() {
                let key = keys.value(row);
                let known = plan.versions.get(key).or_else(|| stored.get(key));
                if known.is_some_and(|&known| known >= version) {
                    continue;
                }
                if let Some((request, row)) = places.insert(key, (request, row)) {
                    plan.keep[request][row] = false;
                }
                plan.keep[request][row] = true;
                plan.applied[request] += 1;
                plan.versions.insert(key.to_owned(), version);
            }
        }
        Ok(plan)
    }

    pub fn rows(&self, group: &[RecordBatch]) -> Result<Vec<RecordBatch>> {
        let mut rows = Vec::with_capacity(group.len());
        for (batch, keep) in group.iter().zip(&self.keep) {
            if keep.iter().all(|&keep| keep) {
                rows.push(batch.clone());
            } else if keep.contains(&true) {
                let keep = BooleanArray::from(keep.clone());
                rows.push(filter_record_batch(batch, &keep).map_err(Error::internal)?);
            }
        }
        Ok(rows)
    }
}

/// The stored versions of all documents in a group, including deleted ones.
pub(crate) async fn stored(table: &Table, group: &[RecordBatch]) -> Result<HashMap<String, i64>> {
    let mut wanted = Vec::new();
    for batch in group {
        let keys = column::<StringArray>(batch, DOC_KEY)?;
        wanted.extend(keys.iter().flatten().map(|key| lit(key.to_owned())));
    }
    let mut found = table
        .query()
        .only_if_expr(is_in(col(DOC_KEY), wanted))
        .select(Select::columns(&[DOC_KEY, REVISION]))
        .execute()
        .await?;
    let mut stored = HashMap::new();
    while let Some(rows) = found.try_next().await? {
        let keys = column::<StringArray>(&rows, DOC_KEY)?;
        let versions = column::<Int64Array>(&rows, REVISION)?;
        let versions = versions.values().iter().copied();
        stored.extend(keys.iter().flatten().map(str::to_owned).zip(versions));
    }
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn batch(rows: &[(&str, i64)]) -> RecordBatch {
        let keys = StringArray::from_iter_values(rows.iter().map(|row| row.0));
        let versions = Int64Array::from_iter_values(rows.iter().map(|row| row.1));
        let columns: [(_, arrow_array::ArrayRef); 2] =
            [(DOC_KEY, Arc::new(keys)), (REVISION, Arc::new(versions))];
        RecordBatch::try_from_iter(columns).unwrap()
    }

    #[test]
    fn a_plan_equals_one_request_after_another() {
        // Few IDs and versions, so that requests collide in every way.
        let mut random = 7_u64;
        let mut next = |limit: u64| {
            random = random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (random >> 33) % limit
        };
        let ids = ["a", "b", "c", "d", "e"];
        for _ in 0..500 {
            let mut stored = HashMap::new();
            for id in ids {
                if next(2) == 0 {
                    stored.insert(id.to_owned(), next(6) as i64);
                }
            }
            let group: Vec<_> = (0..1 + next(5))
                .map(|_| {
                    let mut rows = Vec::new();
                    for id in ids {
                        if next(3) != 0 {
                            rows.push((id, next(6) as i64));
                        }
                    }
                    batch(&rows)
                })
                .collect();
            let plan = Plan::new(&group, &stored).unwrap();

            let mut expected = stored.clone();
            for (request, applied) in group.iter().zip(&plan.applied) {
                let mut changed = 0;
                let keys = column::<StringArray>(request, DOC_KEY).unwrap();
                let versions = column::<Int64Array>(request, REVISION).unwrap();
                for (key, version) in keys.iter().flatten().zip(versions.values()) {
                    if expected.get(key).is_none_or(|known| known < version) {
                        expected.insert(key.to_owned(), *version);
                        changed += 1;
                    }
                }
                assert_eq!(*applied, changed);
            }
            // The merge sees each ID once, and only with a newer version.
            let mut merged = stored.clone();
            let mut written = 0;
            for rows in plan.rows(&group).unwrap() {
                let keys = column::<StringArray>(&rows, DOC_KEY).unwrap();
                let versions = column::<Int64Array>(&rows, REVISION).unwrap();
                for (key, version) in keys.iter().flatten().zip(versions.values()) {
                    assert!(merged.insert(key.to_owned(), *version) < Some(*version));
                    assert_eq!(plan.versions[key], *version);
                    written += 1;
                }
            }
            assert_eq!(merged, expected);
            assert_eq!(written, plan.versions.len());
        }
    }

    #[test]
    fn a_commit_has_a_limit_but_takes_at_least_one_request() {
        let rows = |n: usize| batch(&vec![("a", 1); n]);
        let queue = Queue::default();
        let _kept: Vec<_> = [600, 400, 1, MAX_BATCH, 1]
            .map(|n| queue.push(rows(n)))
            .into();
        drop(queue.push(rows(5)));
        let sizes = || {
            queue
                .take()
                .0
                .iter()
                .map(RecordBatch::num_rows)
                .collect::<Vec<_>>()
        };
        assert_eq!(sizes(), [600, 400]);
        assert_eq!(sizes(), [1]);
        assert_eq!(sizes(), [MAX_BATCH]);
        assert_eq!(sizes(), [1]);
        assert!(sizes().is_empty());
    }
}
