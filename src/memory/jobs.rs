//! How many tiles a build cuts (or renders) at once.
//!
//! Each job holds a tile's working memory while it runs: the rows it
//! selected, the encoded features, the protobuf and the gzipped tile (and,
//! rendering tile by tile, the rows PostGIS sent). Those are measured as
//! tiles are cut, and the build runs as many jobs as fit in the memory left:
//! what remains of its budget, of the process's shared limit, and of what
//! the system can still give (see [`super::sysmem`]), whichever is least.
//! It is decided again between zooms and between chunks of tiles, so the
//! count comes back up as memory frees.

use tracing::{debug, info};

use super::budget::Budget;
use super::status::BuildStatus;
use super::sysmem;
use crate::metrics::metrics;

/// A job's measured working memory is counted this many times over, for
/// what the allocator keeps around it and short-lived copies the
/// measurement doesn't see.
const SLACK: f64 = 1.5;

/// What limits the memory jobs may use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Room {
    pub bytes: u64,
    pub by: &'static str,
}

impl Room {
    fn min(self, other: Room) -> Room {
        if other.bytes < self.bytes {
            other
        } else {
            self
        }
    }
}

/// The memory left for jobs of a build holding `held` bytes (its store and
/// the writer's batches) under `budget`.
pub(crate) fn room(budget: &Budget, held: u64) -> Room {
    // What the build already reserved for its jobs is theirs to use.
    let own_work = budget.reserved().saturating_sub(held);
    let mut room = Room {
        bytes: budget.limit().saturating_sub(held),
        by: "the build's memory_limit_mb",
    }
    .min(Room {
        bytes: budget.scheduler().free() + own_work,
        by: "[memory] memory_limit_mb",
    });
    if let Some(system) = sysmem::room() {
        room = room.min(Room {
            // The system's figure counts what this build's jobs hold now.
            bytes: system.bytes + own_work,
            by: system.source.as_str(),
        });
    }
    room
}

/// The system can't give even one job the memory it needs: the build stops
/// before the process is killed for it.
#[derive(Debug, Clone)]
pub(crate) struct LowMemory {
    pub needed: u64,
    pub available: u64,
    pub by: &'static str,
}

impl std::fmt::Display for LowMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stopped before running out of memory: one tile needs about {:.1} MB, and {} leaves {:.1} MB",
            mb(self.needed),
            self.by,
            mb(self.available)
        )
    }
}

impl std::error::Error for LowMemory {}

/// Whether the system leaves too little for one job taking `needed` bytes
/// (as measured, without slack), when the build's jobs hold `own` now.
fn too_little(needed: u64, own: u64, system: Option<sysmem::SystemRoom>) -> Option<LowMemory> {
    let system = system?;
    let available = system.bytes + own;
    (needed > 0 && available < needed).then(|| LowMemory {
        needed,
        available,
        by: system.source.as_str(),
    })
}

/// The job count of one build.
pub(crate) struct Jobs {
    source: String,
    configured: usize,
    /// The largest working memory one tile took, this zoom and the last.
    this_zoom: u64,
    last_zoom: u64,
    current: usize,
    /// The count last logged at info level (0: none yet).
    logged: usize,
    reason: String,
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// `configured` jobs, fewer if `room` doesn't hold that many of `per_job`
/// bytes (at least one). With nothing measured yet, one job measures.
fn decide(configured: usize, per_job: u64, room: Room) -> (usize, String) {
    let configured = configured.max(1);
    if per_job == 0 {
        return (1, "1 job until a tile has been measured".to_string());
    }
    let fit = (room.bytes / per_job).max(1) as usize;
    let jobs = fit.min(configured);
    let reason = if jobs < configured {
        format!(
            "{configured} → {jobs} jobs: {:.0} MB available ({}), {:.1} MB per job",
            mb(room.bytes),
            room.by,
            mb(per_job)
        )
    } else {
        format!(
            "{jobs} jobs: {:.0} MB available ({}), {:.1} MB per job",
            mb(room.bytes),
            room.by,
            mb(per_job)
        )
    };
    (jobs, reason)
}

impl Jobs {
    pub fn new(source: &str, configured: usize) -> Self {
        Self {
            source: source.to_string(),
            configured: configured.max(1),
            this_zoom: 0,
            last_zoom: 0,
            current: 0,
            logged: 0,
            reason: String::new(),
        }
    }

    /// One tile took `bytes` of working memory.
    pub fn observe(&mut self, bytes: usize) {
        self.this_zoom = self.this_zoom.max(bytes as u64);
    }

    /// A new zoom: tiles there are measured afresh, starting from the last
    /// zoom's largest.
    pub fn next_zoom(&mut self) {
        if self.this_zoom > 0 {
            self.last_zoom = self.this_zoom;
        }
        self.this_zoom = 0;
    }

    /// One job's working memory, as far as measured (0: not yet).
    pub fn per_job(&self) -> u64 {
        (self.this_zoom.max(self.last_zoom) as f64 * SLACK) as u64
    }

    /// Decide the job count for `room`, reporting a change.
    pub fn plan(&mut self, room: Room, status: Option<&BuildStatus>) -> usize {
        let (jobs, reason) = decide(self.configured, self.per_job(), room);
        if jobs != self.current {
            if self.per_job() > 0 && self.worth_logging(jobs) {
                info!("Source '{}': {}", self.source, reason);
                self.logged = jobs;
            } else {
                debug!("Source '{}': {}", self.source, reason);
            }
            metrics()
                .memory_build_jobs
                .with(&[&self.source])
                .set(jobs as i64);
        }
        self.current = jobs;
        self.reason = reason;
        if let Some(status) = status {
            status.set_jobs(jobs, self.configured, &self.reason);
        }
        jobs
    }

    /// A change to `jobs` worth a line in the log: the first time it is
    /// below the configured count, and then by a quarter of it or more (not
    /// every job up and down as tiles grow and shrink).
    fn worth_logging(&self, jobs: usize) -> bool {
        let last = if self.logged == 0 {
            self.configured
        } else {
            self.logged
        };
        jobs != last
            && (jobs.abs_diff(last) * 4 >= self.configured || jobs == 1 || jobs == self.configured)
    }

    /// Reserve the jobs' memory (on top of `held`) in `budget`, as many of
    /// them as it gives room for: what [`Self::plan`] decided, or fewer if
    /// another build took memory meanwhile.
    pub fn reserve(
        &mut self,
        budget: &mut Budget,
        held: u64,
        status: Option<&BuildStatus>,
    ) -> Result<usize, LowMemory> {
        let per_job = self.per_job();
        let mut jobs = self.plan(room(budget, held), status);
        while jobs > 1 && budget.try_charge(held + jobs as u64 * per_job).is_err() {
            jobs -= 1;
        }
        if jobs == 1 {
            // One job always runs, unless the system hasn't the memory for
            // it: then the build stops here rather than be killed.
            let own = budget.reserved().saturating_sub(held);
            if let Some(low) = too_little(self.this_zoom.max(self.last_zoom), own, sysmem::room()) {
                return Err(low);
            }
            let _ = budget.try_charge(held + per_job);
        }
        if jobs != self.current {
            self.current = jobs;
            metrics()
                .memory_build_jobs
                .with(&[&self.source])
                .set(jobs as i64);
            if let Some(status) = status {
                status.set_jobs(jobs, self.configured, &self.reason);
            }
        }
        Ok(jobs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_fit_the_room_and_say_why() {
        let room = |mb: u64| Room {
            bytes: mb << 20,
            by: "cgroup",
        };
        assert_eq!(decide(8, 0, room(1000)).0, 1, "unmeasured: one job");
        let (jobs, reason) = decide(8, 120 << 20, room(410));
        assert_eq!(jobs, 3);
        assert_eq!(
            reason,
            "8 → 3 jobs: 410 MB available (cgroup), 120.0 MB per job"
        );
        let (jobs, reason) = decide(8, 10 << 20, room(410));
        assert_eq!(jobs, 8);
        assert!(reason.starts_with("8 jobs: 410 MB"), "{reason}");
        assert_eq!(decide(8, 500 << 20, room(10)).0, 1, "never fewer than one");
    }

    #[test]
    fn a_job_the_system_cant_hold_stops_the_build() {
        let system = |mb: u64| {
            Some(sysmem::SystemRoom {
                bytes: mb << 20,
                source: sysmem::RoomSource::Cgroup,
            })
        };
        assert!(too_little(10 << 20, 0, system(100)).is_none());
        assert!(too_little(10 << 20, 0, None).is_none(), "unknown: go on");
        assert!(too_little(0, 0, system(0)).is_none(), "unmeasured: go on");
        let low = too_little(10 << 20, 2 << 20, system(5)).unwrap();
        assert_eq!(low.available, 7 << 20);
        assert_eq!(
            low.to_string(),
            "stopped before running out of memory: one tile needs about 10.0 MB, and cgroup leaves 7.0 MB"
        );
    }

    #[test]
    fn a_zoom_starts_from_the_last_ones_measure() {
        let mut jobs = Jobs::new("s", 4);
        assert_eq!(jobs.per_job(), 0);
        jobs.observe(1000);
        jobs.observe(4000);
        jobs.observe(2000);
        assert_eq!(jobs.per_job(), 6000);
        jobs.next_zoom();
        assert_eq!(jobs.per_job(), 6000);
        jobs.observe(100);
        jobs.next_zoom();
        // The zoom before measured 100 bytes at most: it goes down
        assert_eq!(jobs.per_job(), 150);
    }
}
