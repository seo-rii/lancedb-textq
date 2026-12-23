//! Optimize an index in the background once enough writes have accumulated. Searches
//! scan every row that is not indexed yet, and each small write adds files to open.
use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;

use crate::{
    api::Service,
    env,
    error::Result,
    queue::{Queue, QueueConfig},
    store::{Collection, Optimized, jitter},
};

/// Spend at most a tenth of the time on one index, however fast it grows.
const REST: u32 = 9;
/// The clocks of two servers and of the queue can differ by this much.
const CLOCK_SKEW: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct MaintenanceConfig {
    /// Optimize once a search index lacks this many rows. Zero disables it.
    pub optimize_after_rows: u64,
    /// Wait after a write before looking, so that one run covers a whole burst.
    pub delay: Duration,
    /// Let this queue start the work instead of a timer in the server. It needs
    /// [`AppBuilder::optimize_key`](crate::AppBuilder::optimize_key).
    pub queue: Option<QueueConfig>,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            optimize_after_rows: 500,
            delay: Duration::from_secs(60),
            queue: None,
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
            ..default
        })
    }
}

pub(crate) struct Maintenance {
    rows: u64,
    delay: Duration,
    queue: Option<Queue>,
    /// Held during a run. Indexes that are written together would otherwise compete
    /// for memory.
    running: tokio::sync::Mutex<()>,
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
            running: tokio::sync::Mutex::new(()),
        })
    }
}

/// The background work of one index in this process.
#[derive(Default)]
pub struct Schedule {
    waiting: AtomicBool,
    /// The slot of time that a queue was last asked to cover.
    queued: AtomicU64,
    rest_until: Mutex<Option<Instant>>,
}

impl Schedule {
    fn rest(&self, time: Duration) {
        *self.until() = Instant::now().checked_add(time);
    }

    /// How long to leave the index alone from now on.
    fn remaining(&self) -> Duration {
        self.until().map_or(Duration::ZERO, |end| {
            end.saturating_duration_since(Instant::now())
        })
    }

    fn until(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.rest_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Service {
    /// Call this after a write.
    pub(crate) async fn written(self: &Arc<Self>, index: &Arc<Collection>) {
        let rows = self.maintenance.rows;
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
                let done = match service.maintain(&index, rows).await {
                    Ok(outcome) => outcome == Optimized::NotNeeded,
                    // The index was dropped, perhaps by another server.
                    Err(_) => index.is_stale(),
                };
                if done || index.schedule.waiting.swap(true, Ordering::AcqRel) {
                    return;
                }
            }
        });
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
        let outcome = self.maintain(index, rows).await?;
        if outcome != Optimized::NotNeeded {
            // A limit of zero would never end.
            self.enqueue(index, rows.max(1), index.schedule.remaining())
                .await;
        }
        Ok(outcome)
    }

    async fn maintain(&self, index: &Collection, rows: u64) -> Result<Optimized> {
        let Ok(_turn) = self.maintenance.running.try_lock() else {
            return Ok(Optimized::Busy);
        };
        if !index.schedule.remaining().is_zero() {
            return Ok(Optimized::Busy);
        }
        let started = Instant::now();
        let result = self.store.optimize(index, Some(rows)).await;
        let elapsed = started.elapsed();
        let milliseconds = elapsed.as_millis() as u64;
        let name = &index.config.name;
        match &result {
            Ok(Optimized::NotNeeded | Optimized::Busy) => return result,
            Ok(Optimized::Done) => {
                self.metrics.optimization("ok");
                tracing::info!(index = %name, milliseconds, "optimized index");
            }
            Err(_) if index.is_stale() => return result,
            Err(e) => {
                self.metrics.optimization("failed");
                tracing::warn!(index = %name, reason = e.message(), "cannot optimize index");
            }
        }
        index.schedule.rest(elapsed * REST);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_rests_after_a_run() {
        let schedule = Schedule::default();
        assert!(schedule.remaining().is_zero());
        schedule.rest(Duration::from_secs(60));
        assert!(schedule.remaining() > Duration::from_secs(50));
        schedule.rest(Duration::ZERO);
        assert!(schedule.remaining().is_zero());
    }
}
