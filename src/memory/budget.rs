//! Memory budgets and the process-wide build scheduler.
//!
//! Every build counts the bytes its store holds as it loads, against two
//! limits: its source's `memory_limit_mb`, and the process-wide `[memory]
//! memory_limit_mb` that all running builds share. The shared one is
//! reserved in steps as a store grows and released when the build ends, so
//! two builds can never together go past it. A build that would go past
//! either stops loading there, frees what it loaded, and fails with
//! [`OverBudget`] (or falls back, as its source says): it never takes the
//! memory and lets the process run out.
//!
//! The scheduler also caps how many builds run at once (`[memory]
//! max_concurrent_builds`) and owns the thread pool tiles are cut on.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use crate::config::MemoryConfig;

/// The shared limit is reserved in steps of this many bytes.
const RESERVE_STEP: u64 = 16 * 1024 * 1024;

pub(crate) struct Scheduler {
    slots: Arc<Semaphore>,
    limit: u64,
    reserved: AtomicU64,
    /// Woken whenever a build gives memory back.
    released: Notify,
    threads: usize,
    pool: OnceLock<rayon::ThreadPool>,
}

static SCHEDULER: OnceLock<Scheduler> = OnceLock::new();

/// Set the process's limits from `[memory]`. The first call wins; later
/// calls (a second config load in tests) keep the first limits.
pub(crate) fn configure(config: &MemoryConfig) {
    let _ = SCHEDULER.set(Scheduler::new(config));
}

/// The process's scheduler, with the default limits if none were configured.
pub(crate) fn scheduler() -> &'static Scheduler {
    SCHEDULER.get_or_init(|| Scheduler::new(&MemoryConfig::default()))
}

impl Scheduler {
    fn new(config: &MemoryConfig) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(config.max_concurrent_builds())),
            limit: config.memory_limit_bytes(),
            reserved: AtomicU64::new(0),
            released: Notify::new(),
            threads: config.threads(),
            pool: OnceLock::new(),
        }
    }

    /// Wait for a build slot.
    pub async fn acquire(&self) -> OwnedSemaphorePermit {
        self.slots
            .clone()
            .acquire_owned()
            .await
            .expect("the build semaphore is never closed")
    }

    pub fn reserved(&self) -> u64 {
        self.reserved.load(Ordering::Acquire)
    }

    /// Take `bytes` more of the shared limit, if it has them.
    fn try_reserve(&self, bytes: u64) -> bool {
        // A compare-exchange loop rather than `fetch_update`, which newer Rust
        // deprecates for `try_update` (too new for the minimum toolchain)
        let mut current = self.reserved.load(Ordering::Acquire);
        loop {
            let Some(next) = current.checked_add(bytes).filter(|n| *n <= self.limit) else {
                return false;
            };
            match self.reserved.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    fn release(&self, bytes: u64) {
        if bytes > 0 {
            self.reserved.fetch_sub(bytes, Ordering::AcqRel);
            self.released.notify_waiters();
        }
    }

    /// The shared limit: `[memory] memory_limit_mb`.
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// What is left of the shared limit.
    pub fn free(&self) -> u64 {
        self.limit.saturating_sub(self.reserved())
    }

    /// The pool tiles are cut on: `[memory] threads` threads.
    pub fn pool(&self) -> &rayon::ThreadPool {
        self.pool.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(self.threads)
                .thread_name(|i| format!("tilefeed-cut-{i}"))
                .build()
                .expect("the tile cutting pool starts")
        })
    }

    pub fn threads(&self) -> usize {
        self.threads
    }
}

/// A build went past its memory budget.
#[derive(Debug, Clone)]
pub(crate) struct OverBudget {
    /// Bytes the store needed when it stopped.
    pub needed: u64,
    pub limit: u64,
    /// The process-wide limit (shared with other builds), not the source's.
    pub shared: bool,
}

impl std::fmt::Display for OverBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
        if self.shared {
            write!(
                f,
                "the build needs more than the {:.0} MB the process's builds share \
                 ([memory] memory_limit_mb; {:.0} MB loaded so far, the rest held by other builds)",
                mb(self.limit),
                mb(self.needed)
            )
        } else {
            write!(
                f,
                "the build needs more than its {:.0} MB budget ([sources.memory] \
                 memory_limit_mb; stopped loading at {:.0} MB)",
                mb(self.limit),
                mb(self.needed)
            )
        }
    }
}

impl std::error::Error for OverBudget {}

/// One build's memory: what it holds now, its peak, and its share of the
/// process-wide limit, given back when it is dropped.
pub(crate) struct Budget {
    limit: u64,
    reserved: u64,
    peak: u64,
    scheduler: &'static Scheduler,
}

impl Budget {
    pub fn new(limit: u64) -> Self {
        Self::with_scheduler(limit, scheduler())
    }

    pub fn with_scheduler(limit: u64, scheduler: &'static Scheduler) -> Self {
        Self {
            limit,
            reserved: 0,
            peak: 0,
            scheduler,
        }
    }

    /// The build holds `bytes` now: fine, or over a limit.
    pub fn charge(&mut self, bytes: u64) -> Result<(), OverBudget> {
        self.peak = self.peak.max(bytes);
        if bytes > self.limit {
            return Err(OverBudget {
                needed: bytes,
                limit: self.limit,
                shared: false,
            });
        }
        if bytes > self.reserved {
            let want = (bytes.saturating_add(RESERVE_STEP - 1) / RESERVE_STEP * RESERVE_STEP)
                .min(self.limit);
            if !self.scheduler.try_reserve(want - self.reserved) {
                return Err(OverBudget {
                    needed: bytes,
                    limit: self.scheduler.limit,
                    shared: true,
                });
            }
            self.reserved = want;
        }
        Ok(())
    }

    /// Like [`Self::charge`], but a failure leaves the peak alone: for
    /// asking whether something would fit.
    pub fn try_charge(&mut self, bytes: u64) -> Result<(), OverBudget> {
        let peak = self.peak;
        let charged = self.charge(bytes);
        if charged.is_err() {
            self.peak = peak;
        }
        charged
    }

    /// The most the build held at once.
    pub fn peak(&self) -> u64 {
        self.peak
    }

    /// The build's own limit.
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// What the build has reserved of the shared limit.
    pub fn reserved(&self) -> u64 {
        self.reserved
    }

    pub fn scheduler(&self) -> &'static Scheduler {
        self.scheduler
    }

    /// Give back everything reserved (the store it was for is gone).
    pub fn release_all(&mut self) {
        self.scheduler.release(self.reserved);
        self.reserved = 0;
    }

    /// Wait until `bytes` (at most the build's and the process's limits) can
    /// be reserved, then hold them, so a build doesn't start loading what
    /// other running builds leave no room for. Returns at once when no
    /// other build holds memory. `cancelled` resolving gives up.
    pub async fn reserve_before_loading(
        &mut self,
        bytes: u64,
        cancelled: impl std::future::Future<Output = ()>,
    ) -> Result<(), super::status::Cancelled> {
        let target = bytes.min(self.limit).min(self.scheduler.limit);
        tokio::pin!(cancelled);
        loop {
            let released = self.scheduler.released.notified();
            if target <= self.reserved {
                return Ok(());
            }
            if self.scheduler.try_reserve(target - self.reserved) {
                self.reserved = target;
                return Ok(());
            }
            if self.scheduler.reserved() == self.reserved {
                // Nobody else holds any: nothing to wait for.
                return Ok(());
            }
            tokio::select! {
                _ = released => {}
                _ = &mut cancelled => return Err(super::status::Cancelled),
            }
        }
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        self.scheduler.release(self.reserved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaked(limit_mb: u64, builds: usize) -> &'static Scheduler {
        Box::leak(Box::new(Scheduler::new(&MemoryConfig {
            max_concurrent_builds: Some(builds),
            memory_limit_mb: Some(limit_mb),
            threads: Some(2),
            crash_backoff_secs: None,
        })))
    }

    #[test]
    fn a_build_stops_at_its_own_limit() {
        let s = leaked(1024, 1);
        let mut b = Budget::with_scheduler(100 * 1024 * 1024, s);
        assert!(b.charge(10).is_ok());
        assert!(b.charge(99 * 1024 * 1024).is_ok());
        let err = b.charge(101 * 1024 * 1024).unwrap_err();
        assert!(!err.shared);
        assert!(err.to_string().contains("100 MB budget"), "{err}");
        assert_eq!(b.peak(), 101 * 1024 * 1024);
        // Asking leaves the peak alone
        assert!(b.try_charge(200 * 1024 * 1024).is_err());
        assert_eq!(b.peak(), 101 * 1024 * 1024);
        // Reserved in steps, never past its own limit
        assert_eq!(s.reserved(), 100 * 1024 * 1024);
        drop(b);
        assert_eq!(s.reserved(), 0);
    }

    #[test]
    fn builds_share_the_process_limit() {
        let s = leaked(64, 2);
        let mut a = Budget::with_scheduler(1 << 40, s);
        let mut b = Budget::with_scheduler(1 << 40, s);
        a.charge(40 * 1024 * 1024).unwrap();
        // 48 MB reserved by a, 16 left
        let err = b.charge(20 * 1024 * 1024).unwrap_err();
        assert!(err.shared, "{err}");
        assert!(err.to_string().contains("64 MB"), "{err}");
        drop(a);
        b.charge(20 * 1024 * 1024).unwrap();
        assert_eq!(s.reserved(), 32 * 1024 * 1024);
    }

    #[tokio::test]
    async fn a_build_waits_for_memory_other_builds_hold() {
        let s = leaked(64, 2);
        let mut a = Budget::with_scheduler(1 << 40, s);
        a.charge(48 * 1024 * 1024).unwrap();
        let mut b = Budget::with_scheduler(1 << 40, s);
        let never = std::future::pending::<()>();
        let waiting = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            b.reserve_before_loading(32 * 1024 * 1024, never),
        )
        .await;
        assert!(waiting.is_err(), "16 MB free: it waits");
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            drop(a);
        };
        let (reserved, ()) = tokio::join!(
            b.reserve_before_loading(32 * 1024 * 1024, std::future::pending::<()>()),
            release
        );
        reserved.unwrap();
        assert_eq!(b.reserved(), 32 * 1024 * 1024);
        // More than the whole limit: as much as there is
        let mut c = Budget::with_scheduler(1 << 40, s);
        b.release_all();
        c.reserve_before_loading(1 << 40, std::future::pending::<()>())
            .await
            .unwrap();
        assert_eq!(c.reserved(), 64 * 1024 * 1024);
        // Cancelled while waiting
        let mut d = Budget::with_scheduler(1 << 40, s);
        let cancelled = d.reserve_before_loading(1024, async {}).await;
        assert!(cancelled.is_err());
    }

    #[tokio::test]
    async fn builds_wait_for_a_slot() {
        let s = leaked(64, 1);
        let first = s.acquire().await;
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(50), s.acquire()).await;
        assert!(waiting.is_err(), "a second build waits while one runs");
        drop(first);
        let _second = s.acquire().await;
    }
}
