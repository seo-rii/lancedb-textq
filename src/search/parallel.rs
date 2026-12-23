//! Run several scans at the same time, but read their batches one scan after the other.
//!
//! Every scan goes on until it ends. Scans share what they load, such as the metadata of a
//! file, and the first one that needs it loads it for all. If nobody polled that scan, the
//! others would wait for it forever.
use std::{
    collections::VecDeque,
    future::poll_fn,
    task::{Context, Poll},
};

use arrow_array::RecordBatch;
use futures::{StreamExt, stream::BoxStream};

use crate::error::Result;

/// The rest start as soon as earlier ones have been read.
const MAX_SCANS: usize = 8;

/// Memory for the batches of a scan that wait for their turn.
const MAX_AHEAD: usize = 4 << 20;

pub(super) type Batches = BoxStream<'static, Result<RecordBatch>>;

/// Starts a scan. It finds the same batches each time.
pub(super) type Start = Box<dyn Fn() -> Batches + Send>;

enum State {
    Running(Batches),
    /// It found too much before its turn, so it starts again then.
    Postponed,
    Ended,
}

struct Scan {
    start: Start,
    state: State,
    ahead: VecDeque<RecordBatch>,
    bytes: usize,
}

impl Scan {
    fn new(start: Start) -> Self {
        Self {
            state: State::Running(start()),
            start,
            ahead: VecDeque::new(),
            bytes: 0,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<RecordBatch>>> {
        if let Some(batch) = self.ahead.pop_front() {
            return Poll::Ready(Ok(Some(batch)));
        }
        if let State::Postponed = self.state {
            self.state = State::Running((self.start)());
        }
        let State::Running(batches) = &mut self.state else {
            return Poll::Ready(Ok(None));
        };
        let next = batches.poll_next_unpin(cx).map(Option::transpose);
        if let Poll::Ready(Ok(None)) = next {
            self.state = State::Ended;
        }
        next
    }

    /// Go on before its turn until the scan has to wait for something.
    fn advance(&mut self, cx: &mut Context<'_>) -> Result<()> {
        while let State::Running(batches) = &mut self.state {
            match batches.poll_next_unpin(cx) {
                Poll::Ready(Some(batch)) => {
                    let batch = batch?;
                    self.bytes += batch.get_array_memory_size();
                    self.ahead.push_back(batch);
                    if self.bytes > MAX_AHEAD {
                        // Pausing it here could block the others.
                        self.ahead.clear();
                        self.state = State::Postponed;
                    }
                }
                Poll::Ready(None) => self.state = State::Ended,
                Poll::Pending => break,
            }
        }
        Ok(())
    }
}

pub(super) struct Parallel<T> {
    waiting: std::vec::IntoIter<(T, Start)>,
    running: VecDeque<(T, Scan)>,
    current: Option<Scan>,
}

impl<T> Parallel<T> {
    pub fn new(scans: Vec<(T, Start)>) -> Self {
        Self {
            waiting: scans.into_iter(),
            running: VecDeque::new(),
            current: None,
        }
    }

    /// Go on to the next scan. The caller has read all batches of the one before.
    pub fn next(&mut self) -> Option<T> {
        let free = MAX_SCANS - self.running.len();
        let started = self.waiting.by_ref().take(free);
        self.running
            .extend(started.map(|(item, start)| (item, Scan::new(start))));
        let (item, scan) = self.running.pop_front()?;
        self.current = Some(scan);
        Some(item)
    }

    /// The next batch of the current scan.
    pub async fn batch(&mut self) -> Result<Option<RecordBatch>> {
        let Some(current) = &mut self.current else {
            return Ok(None);
        };
        poll_fn(|cx| {
            let next = current.poll(cx);
            if next.is_pending() {
                for (_, scan) in &mut self.running {
                    scan.advance(cx)?;
                }
            }
            next
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use arrow_array::{ArrayRef, UInt64Array};
    use futures::{TryStreamExt, stream};
    use tokio::{
        sync::Mutex,
        time::{sleep, timeout},
    };

    use super::*;
    use crate::error::Error;

    fn batch(value: u64, rows: usize) -> RecordBatch {
        let values: ArrayRef = Arc::new(UInt64Array::from(vec![value; rows]));
        RecordBatch::try_from_iter([("value", values)]).unwrap()
    }

    async fn read<T>(mut scans: Parallel<T>) -> Result<Vec<(T, Vec<u64>)>> {
        let read = async {
            let mut all = Vec::new();
            while let Some(item) = scans.next() {
                let mut values = Vec::new();
                while let Some(batch) = scans.batch().await? {
                    let column = batch.column(0).as_any().downcast_ref::<UInt64Array>();
                    values.push(column.unwrap().value(0));
                }
                all.push((item, values));
            }
            Ok(all)
        };
        timeout(Duration::from_secs(5), read).await.unwrap()
    }

    #[tokio::test]
    async fn a_scan_that_found_something_goes_on_loading() {
        // The second scan has its first batch while it loads what the first one needs, too.
        let shared = Arc::new(Mutex::new(()));
        let load = shared.clone();
        let first: Start = Box::new(move || {
            let shared = shared.clone();
            stream::once(async move {
                sleep(Duration::from_millis(1)).await;
                let _loaded = shared.lock().await;
                Ok(batch(1, 1))
            })
            .boxed()
        });
        let second: Start = Box::new(move || {
            let load = load.clone();
            let part = move |i| {
                let load = load.clone();
                async move {
                    if i == 3 {
                        let _loading = load.lock().await;
                        sleep(Duration::from_millis(5)).await;
                    }
                    Ok(batch(i, 1))
                }
            };
            stream::iter([2, 3]).map(part).buffered(2).boxed()
        });
        let found = read(Parallel::new(vec![("a", first), ("b", second)])).await;
        assert_eq!(found.unwrap(), [("a", vec![1]), ("b", vec![2, 3])]);
    }

    #[tokio::test]
    async fn scans_are_read_in_order_and_a_few_run_at_a_time() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let scans = (0..20)
            .map(|i| {
                let (active, peak) = (active.clone(), peak.clone());
                let start: Start = Box::new(move || {
                    let (active, peak) = (active.clone(), peak.clone());
                    stream::once(async move {
                        let now = 1 + active.fetch_add(1, Ordering::SeqCst);
                        peak.fetch_max(now, Ordering::SeqCst);
                        sleep(Duration::from_millis(20 - i)).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        let found = [Ok(batch(i, 1)), Ok(batch(i + 100, 1))];
                        Ok::<_, Error>(stream::iter(found))
                    })
                    .try_flatten()
                    .boxed()
                });
                (i, start)
            })
            .collect();
        let found = read(Parallel::new(scans)).await.unwrap();
        let expected: Vec<_> = (0..20).map(|i| (i, vec![i, i + 100])).collect();
        assert_eq!(found, expected);
        assert_eq!(peak.load(Ordering::SeqCst), MAX_SCANS);
    }

    #[tokio::test]
    async fn a_scan_that_finds_too_much_before_its_turn_starts_again() {
        let starts = Arc::new(AtomicUsize::new(0));
        let slow: Start = Box::new(|| {
            stream::once(async {
                sleep(Duration::from_millis(5)).await;
                Ok(batch(1, 1))
            })
            .boxed()
        });
        let started = starts.clone();
        let large: Start = Box::new(move || {
            started.fetch_add(1, Ordering::SeqCst);
            // Two of these are more than a scan may hold.
            let rows = MAX_AHEAD / size_of::<u64>() * 2 / 3;
            stream::iter((0..5).map(move |i| Ok(batch(i, rows)))).boxed()
        });
        let found = read(Parallel::new(vec![((), slow), ((), large)])).await;
        assert_eq!(found.unwrap()[1].1, [0, 1, 2, 3, 4]);
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_error_in_any_scan_ends_the_search() {
        let endless: Start = Box::new(|| stream::pending().boxed());
        let failing: Start =
            Box::new(|| stream::iter([Ok(batch(1, 1)), Err(Error::bad("no"))]).boxed());
        assert!(
            read(Parallel::new(vec![((), endless), ((), failing)]))
                .await
                .is_err()
        );
    }
}
