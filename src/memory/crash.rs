//! What a build left behind when it didn't finish, and what the next
//! attempt does about it.
//!
//! Before a build starts, it records the attempt in a small journal next to
//! its work file (source, definition fingerprint, work file, jobs, budget),
//! and marks it finished when it ends, however it ends. A journal still
//! saying `running` when the next build of the same definition opens it
//! means the process died mid-build (killed by the OS for its memory,
//! most likely). Each such crash steps the next attempt down a ladder,
//! from the most memory-hungry way of building to the least: fewer jobs,
//! then by chunks, then by smaller chunks, then tile by tile, and for a
//! pre-build, then not at all (its tiles render on demand). A changed
//! definition, a finished build, or an admin reset starts the ladder over.
//!
//! The journal and the work file are found again by the definition's
//! fingerprint, so a restarted process (or a re-PUT of the same admin
//! definition) resumes where the last attempt stopped.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use super::status::BuildStatus;
use crate::config::SourceConfig;
use crate::metrics::metrics;

/// How far a build steps down after crashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// However it fits, with every job memory allows.
    #[default]
    Full,
    /// Half the jobs.
    FewerJobs,
    /// Never in memory at once: by chunks or tile by tile (half the jobs).
    Chunked,
    /// By chunks a quarter of the size (one zoom deeper), half the jobs.
    DeeperChunks,
    /// Tile by tile from PostGIS, half the jobs.
    PerTile,
    /// A pre-build not run at all: its tiles render on demand.
    Disabled,
}

impl Step {
    /// The step after `crashes` crashes in a row. A pre-build ends disabled;
    /// a generation, which must produce its file, tile by tile.
    pub fn after(crashes: u32, prebuild: bool) -> Step {
        match crashes {
            0 => Step::Full,
            1 => Step::FewerJobs,
            2 => Step::Chunked,
            3 => Step::DeeperChunks,
            4 => Step::PerTile,
            _ if prebuild => Step::Disabled,
            _ => Step::PerTile,
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Step::Full => "the usual build",
            Step::FewerJobs => "half the jobs",
            Step::Chunked => "by chunks, half the jobs",
            Step::DeeperChunks => "by smaller chunks, half the jobs",
            Step::PerTile => "tile by tile, half the jobs",
            Step::Disabled => "no pre-build: tiles render on demand",
        }
    }

    /// The jobs a build may run at this step, of `configured`.
    pub fn max_jobs(self, configured: usize) -> usize {
        if self == Step::Full {
            configured.max(1)
        } else {
            (configured / 2).max(1)
        }
    }

    /// Whether the build may hold all the data at once.
    pub fn allows_memory(self) -> bool {
        self <= Step::FewerJobs
    }

    /// What chunk estimates are multiplied by: four times the size is one
    /// zoom deeper.
    pub fn chunk_factor(self) -> f64 {
        if self >= Step::DeeperChunks {
            4.0
        } else {
            1.0
        }
    }

    pub fn per_tile_only(self) -> bool {
        self >= Step::PerTile
    }
}

/// How the last attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    /// Started and not finished: if the journal still says so when the next
    /// attempt opens it, the process died.
    #[default]
    Running,
    Done,
    Failed,
    /// Cancelled, or tilefeed shut down: not a crash.
    Interrupted,
    /// Panicked in a way that ended the build; counted as a crash.
    Crashed,
    /// Stopped itself before running out of memory; counted as a crash.
    Stopped,
    /// An admin reset the crash count.
    Reset,
}

/// The journal of one source and definition, as stored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Record {
    pub source: String,
    pub fingerprint: String,
    pub work_file: String,
    pub state: State,
    /// Attempts at this definition so far.
    pub attempt: u32,
    /// Crashes in a row (not counting the attempt running now).
    pub crashes: u32,
    pub step: Step,
    pub jobs: usize,
    pub budget_mb: u64,
    pub pid: u32,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    /// Why it stopped, when it stopped itself or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The fingerprint of what a build of `source` draws, zooms `zooms`, of
/// kind `kind` ("generate" or "prebuild"): the definition without what
/// only changes how it runs (its budget, fallback, how it connects) or where
/// it is stored, and tilefeed's version (whose encoder drew the work file's
/// tiles). Of the database settings only what decides which rows it reads
/// stays: host, port, dbname and user (as `SourceDatabaseConfig::same_data`).
pub(crate) fn fingerprint(source: &SourceConfig, kind: &str, zooms: (u8, u8)) -> String {
    let mut s = source.clone();
    s.mbtiles_path.clear();
    s.build_dir = None;
    s.watch_files.clear();
    s.channel = None;
    s.max_concurrent_renders = None;
    s.memory.memory_limit_mb = None;
    s.memory.fallback = None;
    if let Some(db) = &mut s.database {
        db.password = None;
        db.password_env = None;
        db.sslmode = None;
        db.sslrootcert = None;
        db.statement_timeout_ms = None;
        db.application_name = None;
        db.jit = None;
    }
    let definition = serde_json::to_string(&s).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    h.update([0]);
    h.update(kind.as_bytes());
    h.update([0, zooms.0, zooms.1, 0]);
    h.update(definition.as_bytes());
    hex::encode(&h.finalize()[..8])
}

/// Where a build keeps its work file; its journal is next to it, with
/// `.json` appended.
pub(crate) fn work_path(source: &SourceConfig, kind: &str, fingerprint: &str) -> PathBuf {
    match &source.build_dir {
        // Admin sources: one directory for every source, keyed by id and
        // fingerprint, which startup leaves alone.
        Some(dir) => Path::new(dir).join(format!("{}-{fingerprint}.{kind}", source.name)),
        // Config sources: next to the file they build or serve.
        None => PathBuf::from(format!("{}.{kind}", source.mbtiles_path)),
    }
}

pub(crate) fn journal_path(work: &Path) -> PathBuf {
    let mut p = work.as_os_str().to_owned();
    p.push(".json");
    PathBuf::from(p)
}

/// Delete a work file and its SQLite companions, keeping its journal (the
/// crash count); whether there was one.
pub(crate) fn remove_work_file(work: &Path) -> bool {
    let existed = work.exists();
    crate::mbtiles::MbtilesStore::remove_files(&work.to_string_lossy());
    existed
}

/// Delete a work file, its SQLite companions and its journal.
pub(crate) fn remove_work(work: &Path) {
    crate::mbtiles::MbtilesStore::remove_files(&work.to_string_lossy());
    let _ = std::fs::remove_file(journal_path(work));
}

/// One lock per work file, so a build of a definition waits for the one
/// before it (cancelled, or carried over) to let go of the file, and
/// cleanup waits for both.
pub(crate) fn work_lock(work: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Drop the locks nobody holds or waits for.
    locks.retain(|_, l| Arc::strong_count(l) > 1);
    locks.entry(work.to_path_buf()).or_default().clone()
}

/// A work file held by this process, across processes: an exclusive
/// `flock` on `<work>.lock`, held for the life of a build, so another
/// tilefeed process neither builds into the same work file nor deletes it
/// (or reads its running attempt as a crash). The lock file goes when the
/// lock does. On Windows the lock is the file opened with no sharing (and
/// deleted when it is closed); on other platforms it always succeeds.
pub(crate) struct OsLock {
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(any(unix, windows))]
    _file: std::fs::File,
}

pub(crate) fn lock_path(work: &Path) -> PathBuf {
    let mut p = work.as_os_str().to_owned();
    p.push(".lock");
    PathBuf::from(p)
}

impl OsLock {
    /// The lock of `work`, or `None` while another process holds it.
    #[cfg(unix)]
    pub fn try_acquire(work: &Path) -> std::io::Result<Option<OsLock>> {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::io::AsRawFd;
        let path = lock_path(work);
        loop {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;
            // SAFETY: flock on a file descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
                    return Ok(None);
                }
                return Err(e);
            }
            // The holder before us may have removed the file as it let go,
            // and another process made a new one: a lock on the old one
            // holds nothing.
            let ours = file.metadata()?;
            match std::fs::metadata(&path) {
                Ok(now) if now.ino() == ours.ino() && now.dev() == ours.dev() => {
                    return Ok(Some(OsLock { path, _file: file }));
                }
                _ => continue,
            }
        }
    }

    /// The lock of `work`, or `None` while another process holds it: the
    /// lock file opened with no sharing, which no other handle (in any
    /// process, as with `flock`) can open until this one closes, and which
    /// Windows deletes when it does, also when the process dies. A handle
    /// from outside tilefeed (an antivirus scan, the search indexer) can
    /// briefly hold the file too, or keep one being deleted from going, so
    /// a busy open is tried again a few times before it counts as held.
    #[cfg(windows)]
    pub fn try_acquire(work: &Path) -> std::io::Result<Option<OsLock>> {
        use std::os::windows::fs::OpenOptionsExt;
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const DELETE: u32 = 0x0001_0000;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        let path = lock_path(work);
        let mut tries = 0;
        loop {
            let opened = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
                .share_mode(0)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .open(&path);
            let e = match opened {
                Ok(file) => return Ok(Some(OsLock { _file: file })),
                Err(e) => e,
            };
            // A file being deleted is still there; with none at all, access
            // is denied to the directory.
            let absent = matches!(path.try_exists(), Ok(false));
            match windows_lock_open_error(e.raw_os_error(), absent) {
                LockOpenError::Fatal => return Err(e),
                LockOpenError::Busy if tries < WINDOWS_LOCK_RETRIES => {
                    tries += 1;
                    std::thread::sleep(WINDOWS_LOCK_RETRY_WAIT);
                }
                LockOpenError::Busy => return Ok(None),
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub fn try_acquire(_: &Path) -> std::io::Result<Option<OsLock>> {
        Ok(Some(OsLock {}))
    }
}

/// Tries again at a busy Windows lock file, [`WINDOWS_LOCK_RETRY_WAIT`]
/// apart, before it counts as held.
#[cfg(windows)]
const WINDOWS_LOCK_RETRIES: u32 = 5;
#[cfg(windows)]
const WINDOWS_LOCK_RETRY_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// What a failed open of a Windows lock file means.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
enum LockOpenError {
    /// Held: by another tilefeed process, or for now by an outside handle.
    Busy,
    /// Anything else: the lock can't be taken there at all.
    Fatal,
}

/// The meaning of the raw OS error of a failed open of a Windows lock
/// file, `absent` if the file isn't there at all. ERROR_SHARING_VIOLATION
/// (32): another handle has it open. ERROR_ACCESS_DENIED (5) on a file
/// that is there: it is being deleted (its holder closed it while an
/// outside handle still has it open), so it is let go, not gone yet; on
/// one that isn't, the directory refuses a new file. Pure, so it is
/// tested on every platform.
#[cfg(any(windows, test))]
fn windows_lock_open_error(code: Option<i32>, absent: bool) -> LockOpenError {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match code {
        Some(ERROR_SHARING_VIOLATION) => LockOpenError::Busy,
        Some(ERROR_ACCESS_DENIED) if !absent => LockOpenError::Busy,
        _ => LockOpenError::Fatal,
    }
}

#[cfg(unix)]
impl Drop for OsLock {
    fn drop(&mut self) {
        // Still holding it: nobody can be relying on this file.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// What [`remove_unless_in_use`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Removal {
    Removed,
    Absent,
    /// Another process holds it.
    InUse,
}

/// Delete `work` and its SQLite companions (and its journal too, with
/// `journal`), unless another process holds it.
pub(crate) fn remove_unless_in_use(work: &Path, journal: bool) -> Removal {
    let lock = match OsLock::try_acquire(work) {
        Ok(Some(lock)) => lock,
        Ok(None) => return Removal::InUse,
        // No lock file can be made there: neither can a work file, so
        // nothing builds there.
        Err(_) => {
            if !work.exists() {
                return Removal::Absent;
            }
            return Removal::InUse;
        }
    };
    let existed = work.exists();
    if journal {
        remove_work(work);
    } else {
        remove_work_file(work);
    }
    drop(lock);
    if existed {
        Removal::Removed
    } else {
        Removal::Absent
    }
}

/// Exponential backoff before an attempt that follows `crashes` crashes:
/// `base`, doubling with each crash after the first, at most ten minutes.
pub(crate) fn backoff_for(base: Duration, crashes: u32) -> Duration {
    if crashes == 0 || base.is_zero() {
        return Duration::ZERO;
    }
    let factor = 1u32 << (crashes - 1).min(16);
    base.saturating_mul(factor).min(Duration::from_secs(600))
}

static BACKOFF: OnceLock<Duration> = OnceLock::new();

/// Set `[memory] crash_backoff_secs`. The first call wins.
pub(crate) fn configure(config: &crate::config::MemoryConfig) {
    let _ = BACKOFF.set(Duration::from_secs(config.crash_backoff_secs()));
}

fn backoff(crashes: u32) -> Duration {
    if cfg!(test) {
        return Duration::ZERO;
    }
    backoff_for(
        *BACKOFF.get_or_init(|| {
            Duration::from_secs(crate::config::MemoryConfig::default().crash_backoff_secs())
        }),
        crashes,
    )
}

/// An attempt at a build, recorded in its journal from [`Journal::begin`]
/// until [`Journal::finish`]. Dropped unfinished (its task aborted at
/// shutdown), it is recorded as interrupted; dropped while panicking, as
/// crashed.
pub(crate) struct Journal {
    path: PathBuf,
    record: Record,
    prebuild: bool,
    running: bool,
}

impl Journal {
    /// Open the journal of a build of `source` with `fingerprint` into
    /// `work`. An attempt the journal says is still running crashed: the
    /// crash is counted, and logged with the step the next attempt takes.
    /// Call it holding [`work_lock`], so no build of this process is
    /// running from it.
    pub fn open(source: &str, fingerprint: &str, work: &Path, prebuild: bool) -> Journal {
        let path = journal_path(work);
        let stored = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Record>(&bytes) {
                Ok(r) => Some(r),
                Err(e) => {
                    warn!(
                        "Source '{source}': ignoring the unreadable build journal {} ({e})",
                        path.display()
                    );
                    None
                }
            },
            Err(_) => None,
        };
        let mut record = match stored {
            Some(r) if r.fingerprint == fingerprint => r,
            _ => Record {
                source: source.to_string(),
                fingerprint: fingerprint.to_string(),
                work_file: work.to_string_lossy().to_string(),
                ..Default::default()
            },
        };
        let crashed = record.state == State::Running && record.attempt > 0;
        match record.state {
            State::Running if record.attempt > 0 => {
                record.crashes += 1;
                let step = Step::after(record.crashes, prebuild);
                warn!(
                    "Previous build of '{}' did not finish (attempt {}, {} crash(es) in a row); stepping down to {}",
                    source,
                    record.attempt,
                    record.crashes,
                    step.describe()
                );
                record.state = State::Crashed;
            }
            State::Done | State::Reset => record.crashes = 0,
            _ => {}
        }
        record.step = Step::after(record.crashes, prebuild);
        let journal = Journal {
            path,
            record,
            prebuild,
            running: false,
        };
        // Counted once: an attempt cancelled before it begins (at shutdown,
        // in its backoff or waiting for a build slot) writes nothing, and
        // the next start would count the same crash again.
        if crashed {
            journal.write();
        }
        journal.publish();
        journal
    }

    pub fn step(&self) -> Step {
        self.record.step
    }

    pub fn crashes(&self) -> u32 {
        self.record.crashes
    }

    pub fn attempt(&self) -> u32 {
        self.record.attempt
    }

    /// How long to wait before this attempt.
    pub fn backoff(&self) -> Duration {
        backoff(self.record.crashes)
    }

    fn publish(&self) {
        let m = metrics();
        m.memory_build_crashes
            .with(&[&self.record.source])
            .set(i64::from(self.record.crashes));
        if self.prebuild {
            m.memory_prebuild_disabled
                .with(&[&self.record.source])
                .set(i64::from(self.record.step == Step::Disabled));
        }
    }

    fn write(&self) {
        let write = || -> std::io::Result<()> {
            let tmp = {
                let mut p = self.path.as_os_str().to_owned();
                p.push(".tmp");
                PathBuf::from(p)
            };
            let bytes = serde_json::to_vec_pretty(&self.record)?;
            {
                use std::io::Write;
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(&bytes)?;
                f.sync_all()?;
            }
            std::fs::rename(&tmp, &self.path)
        };
        if let Err(e) = write() {
            warn!(
                "Source '{}': can't write the build journal {}: {e}",
                self.record.source,
                self.path.display()
            );
        }
    }

    /// Record the attempt as running, with `jobs` and `budget` bytes, and
    /// show it in `status`.
    pub fn begin(&mut self, jobs: usize, budget: u64, status: &BuildStatus) {
        let r = &mut self.record;
        r.attempt += 1;
        r.state = State::Running;
        r.jobs = jobs;
        r.budget_mb = budget / (1024 * 1024);
        r.pid = std::process::id();
        r.started_at = unix_now();
        r.finished_at = None;
        r.reason = None;
        self.running = true;
        status.set_recovery(r.attempt, r.crashes, r.step);
        self.write();
    }

    /// Record how the attempt ended. A finished build starts the ladder
    /// over; a stop for memory counts as a crash and steps the next attempt
    /// down.
    pub fn finish(&mut self, state: State, reason: Option<String>) {
        let r = &mut self.record;
        r.state = state;
        r.finished_at = Some(unix_now());
        r.reason = reason;
        match state {
            State::Done => r.crashes = 0,
            State::Stopped | State::Crashed => r.crashes += 1,
            _ => {}
        }
        r.step = Step::after(r.crashes, self.prebuild);
        self.running = false;
        self.write();
        self.publish();
    }

    /// The build is complete and its work file gone: so is the journal.
    pub fn remove(mut self) {
        self.running = false;
        let _ = std::fs::remove_file(&self.path);
        self.record.crashes = 0;
        self.record.step = Step::Full;
        self.publish();
    }

    /// Record a disabled step without an attempt.
    pub fn record_disabled(&mut self) {
        self.write();
        self.publish();
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        if self.running {
            if std::thread::panicking() {
                self.finish(State::Crashed, Some("the build panicked".to_string()));
            } else {
                self.finish(State::Interrupted, None);
            }
        }
    }
}

/// Start the crash count of a build over (an admin reset): the next attempt
/// is a full one.
pub(crate) fn reset(work: &Path) {
    let path = journal_path(work);
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut record) = serde_json::from_slice::<Record>(&bytes) else {
        let _ = std::fs::remove_file(&path);
        return;
    };
    record.crashes = 0;
    record.step = Step::Full;
    record.state = State::Reset;
    let journal = Journal {
        path,
        record,
        prebuild: true,
        running: false,
    };
    journal.write();
    journal.publish();
    info!(
        "Source '{}': build crash count reset",
        journal.record.source
    );
}

/// Every build running in this process, so a shutdown can stop them.
fn running() -> &'static Mutex<Vec<std::sync::Weak<BuildStatus>>> {
    static RUNNING: OnceLock<Mutex<Vec<std::sync::Weak<BuildStatus>>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

pub(crate) fn track(status: &Arc<BuildStatus>) {
    let mut r = running().lock().unwrap_or_else(|e| e.into_inner());
    r.retain(|w| w.strong_count() > 0);
    r.push(Arc::downgrade(status));
}

/// Cancel every build of this process (tilefeed is shutting down): each
/// records itself as interrupted, not crashed, and keeps its work file for
/// the next start to resume.
pub(crate) fn stop_all() {
    let r = running().lock().unwrap_or_else(|e| e.into_inner());
    for status in r.iter().filter_map(|w| w.upgrade()) {
        status.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Windows lock file another handle has open, or that is being
    /// deleted, is busy (tried again, then held); any other error, and a
    /// denied create of a file that isn't there, is not.
    #[test]
    fn windows_lock_errors_are_busy_or_fatal() {
        use LockOpenError::{Busy, Fatal};
        for (code, absent, want) in [
            (Some(32), false, Busy),
            (Some(32), true, Busy),
            (Some(5), false, Busy),
            (Some(5), true, Fatal),
            (Some(2), true, Fatal),
            (Some(3), true, Fatal),
            (Some(112), false, Fatal),
            (None, false, Fatal),
        ] {
            assert_eq!(
                windows_lock_open_error(code, absent),
                want,
                "{code:?}, absent {absent}"
            );
        }
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "tilefeed-crash-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn crashes_step_down_to_on_demand_only() {
        let d = dir("ladder");
        let work = d.join("s-abc.prebuild");
        let status = BuildStatus::new(0, 4);
        let mut steps = Vec::new();
        for _ in 0..7 {
            let mut j = Journal::open("s", "abc", &work, true);
            steps.push(j.step());
            if j.step() == Step::Disabled {
                j.record_disabled();
                continue;
            }
            j.begin(8, 64 << 20, &status);
            // The process dies here: the journal still says running.
            std::mem::forget(j);
        }
        assert_eq!(
            steps,
            [
                Step::Full,
                Step::FewerJobs,
                Step::Chunked,
                Step::DeeperChunks,
                Step::PerTile,
                Step::Disabled,
                Step::Disabled
            ]
        );
        let disabled = Journal::open("s", "abc", &work, true);
        assert_eq!((disabled.crashes(), disabled.attempt()), (5, 5));
        drop(disabled);

        // A new definition starts over; so does a reset.
        assert_eq!(Journal::open("s", "def", &work, true).step(), Step::Full);
        reset(&work);
        assert_eq!(Journal::open("s", "abc", &work, true).step(), Step::Full);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_crash_is_counted_once_when_the_next_attempt_never_begins() {
        let d = dir("once");
        let work = d.join("w.build");
        let status = BuildStatus::new(0, 4);
        let mut j = Journal::open("s", "f", &work, false);
        j.begin(4, 0, &status);
        std::mem::forget(j); // killed
                             // Restarted, and stopped (or cancelled) before beginning: twice.
        for _ in 0..2 {
            let j = Journal::open("s", "f", &work, false);
            assert_eq!((j.crashes(), j.step()), (1, Step::FewerJobs));
            // The crash is in the journal, so no later start finds the
            // attempt still running and counts (and logs) it again.
            let stored: Record =
                serde_json::from_slice(&std::fs::read(journal_path(&work)).unwrap()).unwrap();
            assert_eq!((stored.state, stored.crashes), (State::Crashed, 1));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn finished_and_interrupted_attempts_are_not_crashes() {
        let d = dir("ends");
        let work = d.join("w.build");
        let status = BuildStatus::new(0, 4);
        let mut j = Journal::open("s", "f", &work, false);
        j.begin(4, 0, &status);
        drop(j); // aborted at shutdown: interrupted
        let mut j = Journal::open("s", "f", &work, false);
        assert_eq!((j.step(), j.crashes()), (Step::Full, 0));
        j.begin(4, 0, &status);
        j.finish(State::Stopped, Some("low memory".into()));
        let mut j = Journal::open("s", "f", &work, false);
        assert_eq!(j.step(), Step::FewerJobs, "a stop for memory counts");
        j.begin(2, 0, &status);
        j.finish(State::Done, None);
        assert_eq!(Journal::open("s", "f", &work, false).step(), Step::Full);
        // A generation never ends disabled.
        assert_eq!(Step::after(9, false), Step::PerTile);
        // A journal that isn't JSON is ignored.
        std::fs::write(journal_path(&work), b"{oops").unwrap();
        assert_eq!(Journal::open("s", "f", &work, false).crashes(), 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn backoff_doubles_up_to_ten_minutes() {
        let s = Duration::from_secs(5);
        assert_eq!(backoff_for(s, 0), Duration::ZERO);
        assert_eq!(backoff_for(s, 1), s);
        assert_eq!(backoff_for(s, 3), Duration::from_secs(20));
        assert_eq!(backoff_for(s, 30), Duration::from_secs(600));
        assert_eq!(backoff_for(Duration::ZERO, 3), Duration::ZERO);
    }

    #[test]
    fn steps_limit_jobs_and_paths() {
        assert_eq!(Step::Full.max_jobs(8), 8);
        assert_eq!(Step::FewerJobs.max_jobs(8), 4);
        assert_eq!(Step::PerTile.max_jobs(1), 1);
        assert!(Step::FewerJobs.allows_memory() && !Step::Chunked.allows_memory());
        assert_eq!(Step::Chunked.chunk_factor(), 1.0);
        assert_eq!(Step::DeeperChunks.chunk_factor(), 4.0);
        assert!(Step::PerTile.per_tile_only() && !Step::DeeperChunks.per_tile_only());
    }

    #[test]
    fn fingerprints_ignore_where_and_how_much() {
        let a: SourceConfig = serde_json::from_value(serde_json::json!({
            "name": "s",
            "mbtiles_path": "/a/x.mbtiles",
            "min_zoom": 0,
            "max_zoom": 4,
            "layers": [{ "name": "l", "table": "t" }],
        }))
        .unwrap();
        let mut b = a.clone();
        b.mbtiles_path = "/b/y.mbtiles".into();
        b.memory.memory_limit_mb = Some(5);
        assert_eq!(
            fingerprint(&a, "prebuild", (0, 4)),
            fingerprint(&b, "prebuild", (0, 4))
        );
        assert_ne!(
            fingerprint(&a, "prebuild", (0, 4)),
            fingerprint(&a, "prebuild", (0, 3))
        );
        b.layers[0].filter = Some("x > 1".into());
        assert_ne!(
            fingerprint(&a, "prebuild", (0, 4)),
            fingerprint(&b, "prebuild", (0, 4))
        );
        assert_eq!(fingerprint(&a, "generate", (0, 4)).len(), 16);
    }

    #[test]
    fn fingerprints_ignore_how_a_build_connects() {
        let with_db = |database: serde_json::Value| -> SourceConfig {
            serde_json::from_value(serde_json::json!({
                "name": "s",
                "mbtiles_path": "/a/x.mbtiles",
                "min_zoom": 0,
                "max_zoom": 4,
                "database": database,
                "layers": [{ "name": "l", "table": "t" }],
            }))
            .unwrap()
        };
        let fp = |s: &SourceConfig| fingerprint(s, "generate", (0, 4));
        let a = with_db(serde_json::json!({
            "host": "db", "user": "reader", "password_env": "PG_A",
            "statement_timeout_ms": 600000, "application_name": "tile-build-1",
            "jit": true,
        }));
        let b = with_db(serde_json::json!({
            "host": "db", "user": "reader", "password": "other",
            "sslmode": "verify-full", "sslrootcert": "/ca.pem",
            "application_name": "tile-build-2",
        }));
        assert_eq!(fp(&a), fp(&b), "the same rows, connected otherwise");
        // Another server, database or role may read other rows
        for other in [
            serde_json::json!({ "host": "db2", "user": "reader" }),
            serde_json::json!({ "host": "db", "user": "owner" }),
            serde_json::json!({ "host": "db", "user": "reader", "port": 5433 }),
            serde_json::json!({ "host": "db", "user": "reader", "dbname": "other" }),
        ] {
            assert_ne!(fp(&a), fp(&with_db(other.clone())), "{other}");
        }
    }
}
