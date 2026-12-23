//! Rank candidates, keep the requested page and count facets.
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

use arrow_array::{Array, StringArray, UInt64Array};
use futures::TryStreamExt;
use lancedb::{
    Table,
    expr::{col, is_in, lit},
    query::{ExecutableQuery, Query, QueryBase, QueryExecutionOptions, Select},
};
use serde_json::{Value, value::RawValue};

use super::column;
use crate::{
    columns, document,
    error::{Error, Result},
    facets::Facets,
    filter::Sort,
    model::Search,
    query::Program,
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Rank {
    Number,
    Exact,
    Substring,
    Normalized,
    Fulltext,
}

pub(super) struct Hit {
    id: String,
    row: u64,
    sort: Vec<Value>,
    rank: Rank,
    score: f32,
    coverage: u32,
}

pub(super) struct Window {
    pub sort: Sort,
    pub sorted: bool,
    pub keep: usize,
    pub hits: Vec<Hit>,
    pub seen: HashSet<u64>,
    /// The same row can arrive again with a better score.
    pub repeats: bool,
    pub facets: Facets,
}

impl Window {
    pub fn columns(&self) -> Vec<&str> {
        let mut columns = vec![columns::DOC_KEY];
        if self.sorted {
            columns.push(columns::SORT);
        }
        columns.extend(self.facets.columns());
        columns
    }

    pub fn options(&self) -> QueryExecutionOptions {
        let mut options = QueryExecutionOptions::default();
        let fields = self.facets.columns().len();
        if fields > 0 {
            // Bound the number of multi-valued lists in each output batch.
            options.max_batch_length = 256 / fields as u32;
        }
        options
    }

    fn compare(sort: &Sort, left: &Hit, right: &Hit) -> Ordering {
        sort.compare(&left.sort, &right.sort)
            .then_with(|| left.rank.cmp(&right.rank))
            .then_with(|| right.coverage.cmp(&left.coverage))
            .then_with(|| right.score.total_cmp(&left.score))
            .then_with(|| left.id.cmp(&right.id))
    }

    // Only the requested page needs full document JSON. Keep a bounded
    // shortlist of ranks and use row IDs to deduplicate substring and full-text hits.
    fn trim(&mut self) {
        if self.repeats {
            let sort = &self.sort;
            self.hits
                .sort_unstable_by(|l, r| l.row.cmp(&r.row).then_with(|| Self::compare(sort, l, r)));
            self.hits.dedup_by_key(|hit| hit.row);
        }
        if self.hits.len() > self.keep {
            self.hits
                .select_nth_unstable_by(self.keep, |l, r| Self::compare(&self.sort, l, r));
            self.hits.truncate(self.keep);
        }
    }

    pub fn add(
        &mut self,
        id: &str,
        row: u64,
        sort: Option<&str>,
        evidence: Evidence,
    ) -> Result<bool> {
        let new = self.seen.insert(row);
        if !new && !self.repeats {
            return Ok(false);
        }
        let sort = match sort {
            None => Vec::new(),
            Some(data) => serde_json::from_str(data).map_err(Error::internal)?,
        };
        self.hits.push(Hit {
            id: id.to_owned(),
            row,
            rank: evidence.rank,
            sort,
            score: evidence.score,
            coverage: evidence.mask.count_ones(),
        });
        if self.hits.len() >= (self.keep * 2).max(512) {
            self.trim();
        }
        Ok(new)
    }

    // Positive expressions can use sparse lookups. For a query such as NOT X, rows
    // matching no leaf may qualify too. Stream their keys through the original
    // visibility gate instead of computing the complement against the whole index.
    pub async fn resolve(
        &mut self,
        table: &Table,
        base: &Query,
        program: Option<&Program>,
        mut evidence: HashMap<u64, Evidence>,
    ) -> Result<()> {
        let projection = Select::columns(&self.columns());
        let options = self.options();
        let counting = self.facets.columns().len() != 0;
        let mut accepted = Vec::new();
        // Natural and hybrid candidates already have their final membership.
        let matches = |item: &Evidence| program.is_none_or(|p| p.matches(item.mask, item.fulltext));
        let complement = program.is_some_and(|p| p.matches(0, 0));
        let mut rows = Vec::new();
        if !complement {
            rows.extend(
                evidence
                    .iter()
                    .filter_map(|(&row, item)| matches(item).then_some(row)),
            );
            rows.sort_unstable();
        }
        let mut chunks = rows.chunks(2048);
        loop {
            let query = if complement {
                base.clone()
            } else if let Some(chunk) = chunks.next() {
                // Only previously authorized IDs from this exact snapshot. Order
                // is irrelevant here, so stream matches without restoring input order.
                let ids = chunk.iter().copied().map(lit).collect();
                table.query().only_if_expr(is_in(col(columns::ROW_ID), ids))
            } else {
                break;
            };
            let mut stream = query
                .select(projection.clone())
                .with_row_id()
                .execute_with_options(options.clone())
                .await?;
            while let Some(batch) = stream.try_next().await? {
                accepted.clear();
                let ids = column::<StringArray>(&batch, columns::DOC_KEY)?;
                let row_ids = column::<UInt64Array>(&batch, columns::ROW_ID)?;
                let sort = self
                    .sorted
                    .then(|| column::<StringArray>(&batch, columns::SORT))
                    .transpose()?;
                for i in 0..batch.num_rows() {
                    let row = row_ids.value(i);
                    let mut item = evidence.remove(&row).unwrap_or_default();
                    if !matches(&item) {
                        continue;
                    }
                    if let Some(program) = program {
                        item.mask &= program.positive_text;
                    }
                    if self.add(ids.value(i), row, sort.map(|s| s.value(i)), item)? && counting {
                        accepted.push(i);
                    }
                }
                self.facets.count(&batch, &accepted)?;
            }
            if complement {
                break;
            }
        }
        if !complement && self.seen.len() != rows.len() {
            return Err(Error::internal("incomplete search result keys"));
        }
        Ok(())
    }

    pub async fn documents(
        &mut self,
        table: &Table,
        request: &Search,
    ) -> Result<Vec<Box<RawValue>>> {
        self.trim();
        self.hits
            .sort_unstable_by(|l, r| Self::compare(&self.sort, l, r));
        let rows: Vec<_> = self
            .hits
            .iter()
            .skip(request.offset)
            .map(|h| h.row)
            .collect();
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut stream = table
            .take_row_ids(rows)
            .select(Select::columns(&[columns::PAYLOAD]))
            .execute()
            .await?;
        let mut hits = Vec::new();
        while let Some(batch) = stream.try_next().await? {
            let data = column::<StringArray>(&batch, columns::PAYLOAD)?;
            for i in 0..data.len() {
                let fields = request.attributes_to_retrieve.as_deref();
                hits.push(document::project(data.value(i), fields)?);
            }
        }
        Ok(hits)
    }
}

// One entry per distinct row across all Boolean leaves. No payloads or text
// survive a scan. The ordinary q path keeps the original bounded shortlist.
pub(super) struct Evidence {
    /// The clauses that matched, and those that did so in a full-text field.
    pub mask: u16,
    pub fulltext: u16,
    pub rank: Rank,
    pub score: f32,
    pub last: Option<Last>,
}

/// The full-text scan that scored a row last. Another field can still raise its score.
pub(super) struct Last {
    pub scan: usize,
    /// The total without this scan.
    pub before: f32,
    pub share: f32,
}

impl Default for Evidence {
    fn default() -> Self {
        Self {
            mask: 0,
            fulltext: 0,
            rank: Rank::Fulltext,
            score: 0.,
            last: None,
        }
    }
}

pub(super) fn check_candidate_limit<T>(rows: &HashMap<u64, T>, row: u64) -> Result<()> {
    if rows.len() >= 1_000_000 && !rows.contains_key(&row) {
        return Err(Error::bad(
            "query exceeds one million candidate rows, narrow the top-level filter",
        ));
    }
    Ok(())
}
