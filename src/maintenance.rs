//! Optimize an index in the background once enough writes have accumulated. Searches
//! scan every row that is not indexed yet, and each small write adds files to open.
//! Then remove the old versions that every write leaves behind.
use std::{
    future::pending,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use tokio::{sync::watch, time::sleep_until};

use crate::{
    api::Service,
    env,
    error::Result,
    queue::{Queue, QueueConfig},
    store::{Collection, Optimized, Pruned, jitter},
};

/// Spend at most a tenth of the time on one index, however fast it grows.
const REST: u32 = 9;
/// The clocks of two servers and of the queue can differ by this much.
const CLOCK_SKEW: Duration = Duration::from_secs(5);
/// Look after indexes without any requests this often.
const REVIEW: Duration = Duration::from_secs(300);
/// An optimization that ends early needs this long to release its lease and to answer.
const FAREWELL: Duration = Duration::from_secs(2);
/// Longer than any shutdown. The clock cannot hold every `Duration`.
const MAX_GRACE: Duration = Duration::from_secs(365 * 24 * 3600);

#[derive(Clone, Debug)]
pub struct MaintenanceConfig {
    /// Optimize once a search index lacks this many rows. Zero disables it.
    pub optimize_after_rows: u64,
    /// Wait after a write before looking, so that one run covers a whole burst.
    pub delay: Duration,
    /// Let this queue start the work instead of a timer in the server. It needs
    /// [`AppBuilder::optimize_key`](crate::AppBuilder::optimize_key).
    pub queue: Option<QueueConfig>,
    /// Remove every version that was replaced this long ago. Zero disables it.
    pub prune_after: Duration,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            optimize_after_rows: 500,
            delay: Duration::from_secs(60),
            queue: None,
            prune_after: Duration::from_secs(7 * 24 * 3600),
        }
    }
}

impl MaintenanceConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let default = Self::default();
        let queue = env::optional("TEXTQ_OPTIMIZE_QUEUE")?;
        let url = env::optional("TEXTQ_OPTIMIZE_URL")?;
        let service_account = env::optional("TEXTQ_OPTIMIZE_SERVICE_ACCOUNT")?;
        let queue = match (queue, url) {
            (Some(queue), Some(url)) => Some(QueueConfig {
                service_account,
                ..QueueConfig::new(queue, url)
            }),
            (None, None) => None,
            _ => anyhow::bail!("set TEXTQ_OPTIMIZE_QUEUE and TEXTQ_OPTIMIZE_URL together"),
        };
        Ok(Self {
            optimize_after_rows: env::parsed("TEXTQ_OPTIMIZE_AFTER_ROWS")?
                .unwrap_or(default.optimize_after_rows),
            queue,
            prune_after: env::parsed("TEXTQ_PRUNE_AFTER_HOURS")?
                .map_or(default.prune_after, |hours: u32| {
                    Duration::from_secs(3600 * u64::from(hours))
                }),
            ..default
        })
    }
}

pub(crate) struct Maintenance {
    rows: u64,
    delay: Duration,
    queue: Option<Queue>,
    prune_after: Duration,
    /// Held during a run. Indexes that are written together would otherwise compete
    /// for memory.
    running: tokio::sync::Mutex<()>,
    /// Set once the server shuts down: when the runs that a client waits for have to end.
    end: watch::Sender<Option<Instant>>,
}

impl Maintenance {
    pub fn new(config: MaintenanceConfig, key: Option<&str>) -> anyhow::Result<Self> {
        let rows = config.optimize_after_rows;
        let queue = config.queue.filter(|_| rows > 0).map(|queue| {
            let key = key.context("an optimization queue needs TEXTQ_OPTIMIZE_KEY")?;
            Queue::new(queue, key)
        });
        Ok(Self {
            rows,
            delay: config.delay,
            queue: queue.transpose()?,
            prune_after: config.prune_after,
            running: tokio::sync::Mutex::new(()),
            end: watch::Sender::new(None),
        })
    }

    /// The server exits within this time. Background work ends now. Work that a client waits
    /// for can go on for a while, but it ends in time to release its lease. The other
    /// servers would otherwise wait minutes for the lease to expire.
    pub fn stop(&self, grace: Duration) {
        let grace = grace.min(MAX_GRACE);
        let end = Instant::now() + grace.saturating_sub(FAREWELL.min(grace / 4));
        self.end
            .send_modify(|known| *known = Some(known.map_or(end, |known| known.min(end))));
    }

    /// Wait until work of this kind has to end.
    pub async fn stopped(&self, work: Work) {
        let mut end = self.end.subscribe();
        loop {
            let known = *end.borrow_and_update();
            let over = async {
                match (known, work) {
                    (None, _) => pending().await,
                    (Some(_), Work::Background) => (),
                    (Some(end), Work::Requested) => sleep_until(end.into()).await,
                }
            };
            tokio::select! {
                () = over => return,
                // Another call can bring the end forward.
                Ok(()) = end.changed() => (),
            }
        }
    }

    fn is_stopping(&self) -> bool {
        self.end.borrow().is_some()
    }

    /// Wait for the background work to end.
    pub async fn drain(&self) {
        let _ = self.running.lock().await;
    }
}

/// Who waits for the result of an optimization.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Work {
    Background,
    Requested,
}

/// The background work of one index in this process.
#[derive(Default)]
pub struct Schedule {
    waiting: AtomicBool,
    /// The slot of time that a queue was last asked to cover.
    queued: AtomicU64,
    /// This server has changed the index, so it may also clean up.
    written: AtomicBool,
    rest: Pause,
    pruned: Pause,
}

/// Leave something alone until this time.
#[derive(Default)]
struct Pause(Mutex<Option<Instant>>);

impl Pause {
    fn start(&self, time: Duration) {
        *self.end() = Instant::now().checked_add(time);
    }

    fn remaining(&self) -> Duration {
        self.end().map_or(Duration::ZERO, |end| {
            end.saturating_duration_since(Instant::now())
        })
    }

    fn end(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Service {
    /// Call this after a write.
    pub(crate) async fn written(self: &Arc<Self>, index: &Arc<Collection>) {
        let rows = self.maintenance.rows;
        index.schedule.written.store(true, Ordering::Release);
        if self.maintenance.queue.is_some() {
            self.enqueue(index, rows, Duration::ZERO).await;
        } else if rows > 0 {
            self.start_timer(index);
        }
    }

    /// The first write starts a timer and the others join it.
    fn start_timer(self: &Arc<Self>, index: &Arc<Collection>) {
        if index.schedule.waiting.swap(true, Ordering::AcqRel) {
            return;
        }
        let Maintenance { rows, delay, .. } = self.maintenance;
        // Do not keep a stopped service alive.
        let (service, index) = (Arc::downgrade(self), index.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(jitter(delay)).await;
                // A write from now on can miss this run, so it starts another timer.
                index.schedule.waiting.store(false, Ordering::Release);
                let Some(service) = service.upgrade() else {
                    return;
                };
                let done = match service.maintain(&index, rows, Work::Background).await {
                    Ok(outcome) => matches!(outcome, Optimized::NotNeeded | Optimized::Stopped),
                    // The index was dropped, perhaps by another server.
                    Err(_) => index.is_stale(),
                };
                if done || index.schedule.waiting.swap(true, Ordering::AcqRel) {
                    return;
                }
            }
        });
    }

    /// Look after the open indexes for as long as this service exists.
    pub(crate) fn start_reviews(self: &Arc<Self>) {
        let service = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(jitter(REVIEW)).await;
                let Some(service) = service.upgrade() else {
                    return;
                };
                service.review().await;
            }
        });
    }

    /// Free the memory of dropped indexes. Clean up those that this server has written to,
    /// because their last versions only become old when no further write starts a timer.
    async fn review(&self) {
        let timers = self.maintenance.rows > 0 && self.maintenance.queue.is_none();
        for index in self.store.review().await {
            if !timers || !index.schedule.written.load(Ordering::Acquire) {
                continue;
            }
            let Ok(_turn) = self.maintenance.running.try_lock() else {
                continue;
            };
            self.prune(&index, Work::Background).await;
        }
    }

    /// Have the queue call [`check`](Self::check) once this wait is over. One call covers
    /// every write of a slot of time, because it comes after the end of the slot. So only
    /// the first write of a slot has to ask.
    async fn enqueue(&self, index: &Collection, rows: u64, wait: Duration) {
        let Some(queue) = &self.maintenance.queue else {
            return;
        };
        let length = (self.maintenance.delay.as_millis() as u64).max(1);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let slot = (now + wait).as_millis() as u64 / length;
        if index.schedule.queued.swap(slot, Ordering::AcqRel) == slot {
            return;
        }
        let end = UNIX_EPOCH + Duration::from_millis((slot + 1) * length) + CLOCK_SKEW;
        let name = &index.config.name;
        match queue.check(name, rows, slot, end).await {
            Ok(()) => self.metrics.optimization_task("ok"),
            // The write itself has succeeded. Another one asks again in the next slot.
            Err(reason) => {
                self.metrics.optimization_task("failed");
                tracing::warn!(index = %name, reason, "cannot queue an optimization");
            }
        }
    }

    /// Optimize an index if enough rows wait for it, and with a queue, look again later
    /// for writes that this run has missed.
    pub(crate) async fn check(&self, index: &Collection, rows: u64) -> Result<Optimized> {
        let outcome = self.maintain(index, rows, Work::Requested).await?;
        // The queue repeats a call that was stopped.
        if !matches!(outcome, Optimized::NotNeeded | Optimized::Stopped) {
            // A limit of zero would never end.
            self.enqueue(index, rows.max(1), index.schedule.rest.remaining())
                .await;
        }
        Ok(outcome)
    }

    async fn maintain(&self, index: &Collection, rows: u64, work: Work) -> Result<Optimized> {
        let Ok(_turn) = self.maintenance.running.try_lock() else {
            return Ok(Optimized::Busy);
        };
        if work == Work::Background && self.maintenance.is_stopping() {
            return Ok(Optimized::Stopped);
        }
        if !index.schedule.rest.remaining().is_zero() {
            return Ok(Optimized::Busy);
        }
        let started = Instant::now();
        let stop = self.maintenance.stopped(work);
        let result = self.store.optimize(index, Some(rows), stop).await;
        let elapsed = started.elapsed();
        let milliseconds = elapsed.as_millis() as u64;
        let name = &index.config.name;
        match &result {
            Ok(Optimized::Busy) => return result,
            Ok(Optimized::Stopped) => {
                tracing::info!(index = %name, milliseconds, "stopped optimizing index");
                return result;
            }
            Ok(Optimized::NotNeeded) => (),
            Ok(Optimized::Done) => {
                self.metrics.optimization("ok");
                tracing::info!(index = %name, milliseconds, "optimized index");
                index.schedule.rest.start(elapsed * REST);
            }
            Err(_) if index.is_stale() => return result,
            Err(e) => {
                self.metrics.optimization("failed");
                tracing::warn!(index = %name, reason = e.detail(), "cannot optimize index");
                index.schedule.rest.start(elapsed * REST);
                return result;
            }
        }
        self.prune(index, work).await;
        result
    }

    /// Remove old versions now and then. A failure only costs storage.
    async fn prune(&self, index: &Collection, work: Work) {
        let age = self.maintenance.prune_after;
        let Schedule { pruned, .. } = &index.schedule;
        if age.is_zero() || !pruned.remaining().is_zero() {
            return;
        }
        // Each time, some versions have been due for a seventh of the age.
        let spare = age / 7;
        pruned.start(spare);
        let name = &index.config.name;
        let stop = self.maintenance.stopped(work);
        match self.store.prune_older(index, age, spare, stop).await {
            Ok(None) => (),
            Ok(Some(removed)) => {
                self.metrics.prune("ok");
                let Pruned { versions, bytes } = removed;
                tracing::info!(index = %name, versions, bytes, "removed old versions");
            }
            Err(_) if index.is_stale() => (),
            Err(e) => {
                self.metrics.prune("failed");
                tracing::warn!(index = %name, reason = e.detail(), "cannot remove old versions");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_rests_after_a_run() {
        let rest = Pause::default();
        assert!(rest.remaining().is_zero());
        rest.start(Duration::from_secs(60));
        assert!(rest.remaining() > Duration::from_secs(50));
        rest.start(Duration::ZERO);
        assert!(rest.remaining().is_zero());
    }
    #[tokio::test]
    async fn the_earliest_end_counts() {
        let maintenance = Maintenance::new(MaintenanceConfig::default(), None).unwrap();
        let end = maintenance.stopped(Work::Requested);
        let mut end = std::pin::pin!(end);
        assert!(futures::poll!(&mut end).is_pending());
        // No period is too long for the clock.
        maintenance.stop(Duration::MAX);
        assert!(maintenance.is_stopping());
        maintenance.stopped(Work::Background).await;
        assert!(futures::poll!(&mut end).is_pending());
        // The one who already waits for the later end learns of the new one.
        maintenance.stop(Duration::from_millis(40));
        maintenance.stop(Duration::from_secs(60));
        let limit = Duration::from_secs(5);
        tokio::time::timeout(limit, end).await.unwrap();
    }
}
