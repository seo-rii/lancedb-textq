//! Optimize an index in the background once enough writes have accumulated. Searches
//! scan every row that is not indexed yet, and each small write adds files to open.
use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    api::Service,
    env,
    store::{Collection, Optimized, jitter},
};

/// Spend at most a tenth of the time on one index, however fast it grows.
const REST: u32 = 9;

#[derive(Clone, Copy, Debug)]
pub struct MaintenanceConfig {
    /// Optimize once a search index lacks this many rows. Zero disables it.
    pub optimize_after_rows: u64,
    /// Wait after a write before looking, so that one run covers a whole burst.
    pub delay: Duration,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            optimize_after_rows: 500,
            delay: Duration::from_secs(60),
        }
    }
}

impl MaintenanceConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let default = Self::default();
        Ok(Self {
            optimize_after_rows: env::parsed("TEXTQ_OPTIMIZE_AFTER_ROWS")?
                .unwrap_or(default.optimize_after_rows),
            ..default
        })
    }
}

/// The background work of one index in this process.
#[derive(Default)]
pub struct Schedule {
    waiting: AtomicBool,
    rest_until: Mutex<Option<Instant>>,
}

impl Schedule {
    fn rest(&self, time: Duration) {
        *self.until() = Instant::now().checked_add(time);
    }

    fn rests(&self) -> bool {
        self.until().is_some_and(|end| Instant::now() < end)
    }

    fn until(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.rest_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Service {
    /// Call this after a write. The first one starts a timer and the others join it.
    pub(crate) fn written(self: &Arc<Self>, index: &Arc<Collection>) {
        let MaintenanceConfig {
            optimize_after_rows: rows,
            delay,
        } = self.maintenance;
        if rows == 0 || index.schedule.waiting.swap(true, Ordering::AcqRel) {
            return;
        }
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
                if service.maintain(&index, rows).await
                    || index.schedule.waiting.swap(true, Ordering::AcqRel)
                {
                    return;
                }
            }
        });
    }

    /// Returns whether nothing is left to do for the writes so far.
    async fn maintain(&self, index: &Collection, rows: u64) -> bool {
        // Indexes that are written together would otherwise compete for memory.
        let _turn = self.optimizing.lock().await;
        if index.schedule.rests() {
            return false;
        }
        let started = Instant::now();
        let result = self.store.optimize(index, Some(rows)).await;
        let elapsed = started.elapsed();
        let milliseconds = elapsed.as_millis() as u64;
        let name = &index.config.name;
        match result {
            Ok(Optimized::NotNeeded) => return true,
            Ok(Optimized::Busy) => return false,
            Ok(Optimized::Done) => {
                self.metrics.optimization("ok");
                tracing::info!(index = %name, milliseconds, "optimized index");
            }
            // The index was dropped, perhaps by another server.
            Err(_) if index.is_stale() => return true,
            Err(e) => {
                self.metrics.optimization("failed");
                tracing::warn!(index = %name, reason = e.message(), "cannot optimize index");
            }
        }
        index.schedule.rest(elapsed * REST);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_rests_after_a_run() {
        let schedule = Schedule::default();
        assert!(!schedule.rests());
        schedule.rest(Duration::from_secs(60));
        assert!(schedule.rests());
        schedule.rest(Duration::ZERO);
        assert!(!schedule.rests());
    }
}
