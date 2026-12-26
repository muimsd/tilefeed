//! A build's work file: an MBTiles next to (never the same as) the file it
//! builds, with tables of its own recording which units of work are
//! finished, committed with their tiles.
//!
//! A unit is a whole zoom of a build in memory, a chunk (every tile under
//! it), or a tile rendered on its own (with whether to go deeper under
//! it). After a crash, the next build of the same definition opens the
//! file, checks it, and skips the units it already has. Once complete, a
//! generated file is renamed into place; a pre-build is copied into the
//! store its source serves from, batch by batch.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use rusqlite::params;
use tracing::{info, warn};

use super::status::BuildStatus;
use crate::mbtiles::MbtilesStore;
use crate::tiles::TileCoord;

/// A finished unit of a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Unit {
    /// Every tile of a zoom, built from all the data in memory.
    Zoom(u8),
    /// Every tile under a chunk.
    Chunk(TileCoord),
    /// One tile rendered from PostGIS, and whether the build goes deeper
    /// under it.
    Tile(TileCoord, bool),
    /// A tile whose chunk outgrew its estimate: rendered on its own and
    /// re-planned below.
    Forced(TileCoord),
}

impl Unit {
    #[cfg(test)]
    pub(crate) fn kind(self) -> &'static str {
        self.row().0
    }

    fn row(self) -> (&'static str, TileCoord, bool) {
        let zoom = |z| TileCoord { z, x: 0, y: 0 };
        match self {
            Unit::Zoom(z) => ("zoom", zoom(z), false),
            Unit::Chunk(t) => ("chunk", t, false),
            Unit::Tile(t, deeper) => ("tile", t, deeper),
            Unit::Forced(t) => ("forced", t, false),
        }
    }
}

/// What a work file says is finished.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    pub zooms: HashSet<u8>,
    pub chunks: HashSet<TileCoord>,
    /// Tiles rendered on their own, and whether to go deeper under each.
    pub tiles: HashMap<TileCoord, bool>,
    pub forced: HashSet<TileCoord>,
    /// The estimate scale the build had reached.
    pub scale: Option<f64>,
}

impl Progress {
    pub fn units(&self) -> usize {
        self.zooms.len() + self.chunks.len() + self.tiles.len() + self.forced.len()
    }
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS tilefeed_build (name TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS tilefeed_build_units (
        kind TEXT NOT NULL, z INTEGER NOT NULL, x INTEGER NOT NULL, y INTEGER NOT NULL,
        deeper INTEGER NOT NULL,
        PRIMARY KEY (kind, z, x, y)
    ) WITHOUT ROWID;
";

/// Record `units` as finished, in the transaction the caller has open.
pub(crate) fn record_units(store: &MbtilesStore, units: &[Unit]) -> Result<()> {
    if units.is_empty() {
        return Ok(());
    }
    let mut stmt = store.conn().prepare_cached(
        "INSERT OR REPLACE INTO tilefeed_build_units (kind, z, x, y, deeper) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for unit in units {
        let (kind, t, deeper) = unit.row();
        stmt.execute(params![kind, t.z, t.x, t.y, deeper])?;
    }
    Ok(())
}

/// Record a setting of the build (its estimate scale).
pub(crate) fn set_meta(store: &MbtilesStore, name: &str, value: &str) -> Result<()> {
    store.conn().execute(
        "INSERT OR REPLACE INTO tilefeed_build (name, value) VALUES (?1, ?2)",
        params![name, value],
    )?;
    Ok(())
}

fn get_meta(store: &MbtilesStore, name: &str) -> Result<Option<String>> {
    match store.conn().query_row(
        "SELECT value FROM tilefeed_build WHERE name = ?1",
        params![name],
        |row| row.get::<_, String>(0),
    ) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn read_progress(store: &MbtilesStore) -> Result<Progress> {
    let mut p = Progress {
        scale: get_meta(store, "scale")?.and_then(|s| s.parse().ok()),
        ..Default::default()
    };
    let mut stmt = store
        .conn()
        .prepare("SELECT kind, z, x, y, deeper FROM tilefeed_build_units")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            TileCoord {
                z: row.get(1)?,
                x: row.get(2)?,
                y: row.get(3)?,
            },
            row.get::<_, bool>(4)?,
        ))
    })?;
    for row in rows {
        let (kind, t, deeper) = row?;
        match kind.as_str() {
            "zoom" => {
                p.zooms.insert(t.z);
            }
            "chunk" => {
                p.chunks.insert(t);
            }
            "tile" => {
                p.tiles.insert(t, deeper);
            }
            "forced" => {
                p.forced.insert(t);
            }
            other => bail!("unknown unit kind {other:?}"),
        }
    }
    Ok(p)
}

/// Open the work file a crashed attempt left at `path`, if it is sound, of
/// `fingerprint` and drew its ids as `ids` does (`PostgisReader::id_schemes`):
/// quick-checked, its metadata and progress readable.
fn reopen(path: &str, fingerprint: &str, ids: &str) -> Result<(MbtilesStore, Progress)> {
    // Opening replays a WAL the crash left behind.
    let store = MbtilesStore::open(path)?;
    store.check_integrity()?;
    match get_meta(&store, "fingerprint").context("no build progress")? {
        Some(f) if f == fingerprint => {}
        Some(_) => bail!("it was built from another definition"),
        None => bail!("it has no fingerprint"),
    }
    if get_meta(&store, "feature_ids")?.as_deref() != Some(ids) {
        bail!("its feature ids were drawn from id columns of other types");
    }
    let progress = read_progress(&store)?;
    Ok((store, progress))
}

/// The work file of a build: resumed if an earlier attempt left a sound
/// one of the same `fingerprint` (and `fresh` isn't asked for), otherwise
/// created empty, with `name`'s metadata.
pub(crate) fn open(
    path: &Path,
    fingerprint: &str,
    ids: &str,
    name: &str,
    description: &str,
    fresh: bool,
) -> Result<(MbtilesStore, Progress)> {
    let p = path.to_string_lossy().to_string();
    if Path::new(&p).exists() && fresh {
        info!(
            "Source '{name}': discarding the work file {p} an earlier build left; building afresh"
        );
    }
    if Path::new(&p).exists() && !fresh {
        match reopen(&p, fingerprint, ids) {
            Ok((store, progress)) => {
                if progress.units() > 0 {
                    info!(
                        "Source '{name}': resuming the work file {p}: {} finished unit(s) kept",
                        progress.units()
                    );
                }
                return Ok((store, progress));
            }
            Err(e) => warn!("Source '{name}': discarding the work file {p}: {e:#}"),
        }
    }
    let store = MbtilesStore::create(&p)?;
    store.write_default_metadata(name, description)?;
    store.conn().execute_batch(SCHEMA)?;
    set_meta(&store, "fingerprint", fingerprint)?;
    set_meta(&store, "feature_ids", ids)?;
    Ok((store, Progress::default()))
}

/// A complete generation: put its tiles in `target`. A target that exists
/// (which a `serve` or `watch` may have open) gets them through one
/// transaction on its own file, as a regeneration swaps them in, so open
/// connections see the new tiles and keep writing to the file served; its
/// WAL is never touched. One that doesn't, or that isn't an MBTiles at all,
/// or is damaged and open in no other process, is replaced by the work
/// file, moved there without its own tables. A target another connection
/// holds (SQLITE_BUSY) is waited for, tried again, and then the finish
/// fails, leaving the work file as it is: `generate --resume` finishes from
/// it, without cutting again.
///
/// Called with no connection of this process to `target` open (see
/// [`MbtilesStore::open_elsewhere`]).
pub(crate) fn finish_into(store: MbtilesStore, work: &Path, target: &str) -> Result<()> {
    store.checkpoint()?;
    // Closing folds the WAL in and removes it.
    drop(store);
    let work_name = work.to_string_lossy().to_string();
    // The work file itself first: one damaged (a bad disk, a write lost)
    // must neither go into the output nor be taken for damage of the
    // output. It is deleted, so the next build starts afresh; the output
    // stays as it is.
    if let Err(e) = MbtilesStore::open(&work_name).and_then(|w| w.check_integrity()) {
        if crate::mbtiles::is_damaged(&e) {
            MbtilesStore::remove_files(&work_name);
            return Err(e.context(format!(
                "The finished work file {work_name} is damaged; {target} is left as it was, \
                 and the next build starts afresh"
            )));
        }
        return Err(e.context(format!("Can't check the finished work file {work_name}")));
    }
    if Path::new(target).exists() {
        let mut tries = 0;
        let swapped = loop {
            // Only tiles and metadata are copied: the work file's own tables
            // stay where they are.
            let swapped = MbtilesStore::open(target).and_then(|live| {
                live.conn().busy_timeout(SWAP_BUSY_TIMEOUT)?;
                live.replace_contents_from(&work_name)?;
                // Folding the WAL in is a nicety: a reader may hold it back.
                let _ = live.checkpoint();
                Ok(())
            });
            match swapped {
                Err(e) if crate::mbtiles::is_busy(&e) && tries < SWAP_TRIES => {
                    tries += 1;
                    tracing::info!("{target} is busy ({e:#}); trying the swap again");
                    std::thread::sleep(SWAP_BUSY_TIMEOUT);
                }
                other => break other,
            }
        };
        let kept = || {
            format!(
                "the new tiles stay in {work_name}: `generate --resume` puts them in place without \
                 cutting them again"
            )
        };
        match swapped {
            Ok(()) => {
                MbtilesStore::remove_files(&work_name);
                return Ok(());
            }
            Err(e) if crate::mbtiles::is_busy(&e) => {
                return Err(e.context(format!("{target} stayed busy; {}", kept())));
            }
            Err(e) => {
                // Asked of the target itself: the swap's error may be the
                // work file's (read through ATTACH), or not say what is
                // wrong (no metadata table).
                let checked = MbtilesStore::open(target).and_then(|t| t.check_integrity());
                let damaged = matches!(&checked, Err(c) if crate::mbtiles::is_damaged(c));
                if !damaged {
                    return Err(e.context(format!(
                        "Failed to put the new tiles into {target}; {}",
                        kept()
                    )));
                }
                if MbtilesStore::open_elsewhere(target) {
                    return Err(e.context(format!(
                        "{target} is damaged, but another process has it open: not replacing it. \
                         Stop that process (or remove the file), then run again; {}",
                        kept()
                    )));
                }
                tracing::warn!("{target} is damaged or not an MBTiles ({e:#}); replacing it");
                MbtilesStore::remove_files(target);
            }
        }
    } else {
        // No live file: a WAL left beside the name is a dead one's, which
        // would be replayed into the new file.
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{target}{suffix}"));
        }
    }
    // The work file becomes the output: without its own tables.
    let store = MbtilesStore::open(&work_name)?;
    store.conn().execute_batch(
        "DROP TABLE IF EXISTS tilefeed_build_units; DROP TABLE IF EXISTS tilefeed_build;",
    )?;
    store.checkpoint()?;
    drop(store);
    std::fs::rename(work, target)
        .with_context(|| format!("Failed to move {} to {target}", work.display()))?;
    for suffix in ["-wal", "-shm"] {
        let mut p = work.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
    Ok(())
}

/// How long a swap into a busy target waits, each of [`SWAP_TRIES`] + 1
/// times.
const SWAP_BUSY_TIMEOUT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(200)
} else {
    crate::mbtiles::BUSY_TIMEOUT
};
const SWAP_TRIES: u32 = 2;

/// Tiles copied into the live store per transaction.
const SWAP_BATCH: usize = 2000;

/// A complete pre-build: copy its tiles into `live`, the store its source
/// serves from, a batch per transaction. A tile already there (rendered on
/// demand or by an update, from data at least as new) is kept, and none is
/// written where data changed since the build began. Returns the tiles
/// copied.
pub(crate) fn swap_into(
    work: &MbtilesStore,
    live: &tokio::sync::Mutex<MbtilesStore>,
    status: &BuildStatus,
) -> Result<u64> {
    let mut after = 0i64;
    let mut copied = 0;
    loop {
        status.check_cancelled()?;
        let mut stmt = work.conn().prepare_cached(
            "SELECT rowid, zoom_level, tile_column, tile_row, tile_data FROM tiles
             WHERE rowid > ?1 ORDER BY rowid LIMIT ?2",
        )?;
        let batch: Vec<(i64, TileCoord, Vec<u8>)> = stmt
            .query_map(params![after, SWAP_BATCH as i64], |row| {
                let z: u8 = row.get(1)?;
                let tms_y: u32 = row.get(3)?;
                Ok((
                    row.get(0)?,
                    TileCoord {
                        z,
                        x: row.get(2)?,
                        y: (1u32 << z) - 1 - tms_y,
                    },
                    row.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let Some(last) = batch.last() else {
            return Ok(copied);
        };
        after = last.0;
        #[cfg(test)]
        test::at_swap_batch(status);
        let store = live.blocking_lock();
        store.begin_transaction()?;
        for (_, t, data) in &batch {
            if status.is_dirty(t) {
                continue;
            }
            match store.put_tile_if_absent(t.z, t.x, t.y, data) {
                Ok(inserted) => {
                    copied += u64::from(inserted);
                    if inserted {
                        // Read from the tables: dropped at the first LISTEN
                        // on its channel if that's still to come, as a
                        // render's tile is (`MbtilesStore::note_unheard`).
                        store.note_render();
                        store.note_unheard(t.z, t.x, t.y);
                    }
                }
                Err(e) => {
                    let _ = store.rollback_transaction();
                    return Err(e);
                }
            }
        }
        // Not an update: renders running now may still store their tiles.
        store.commit_build_transaction()?;
    }
}

/// Hooks for tests.
#[cfg(test)]
pub(crate) mod test {
    use super::BuildStatus;
    use std::collections::HashMap;
    use std::sync::{Arc, Condvar, Mutex};

    /// Holds a build's next batch copied into the live store, past its
    /// cancellation check, before it takes the store's lock.
    #[derive(Default)]
    pub(crate) struct SwapGate {
        state: Mutex<(bool, bool)>,
        changed: Condvar,
    }

    impl SwapGate {
        /// Whether the build is held there.
        pub(crate) fn reached(&self) -> bool {
            self.state.lock().unwrap().0
        }

        pub(crate) fn release(&self) {
            self.state.lock().unwrap().1 = true;
            self.changed.notify_all();
        }
    }

    fn gates() -> &'static Mutex<HashMap<usize, Arc<SwapGate>>> {
        static GATES: std::sync::OnceLock<Mutex<HashMap<usize, Arc<SwapGate>>>> =
            std::sync::OnceLock::new();
        GATES.get_or_init(Default::default)
    }

    pub(crate) fn hold_next_swap_batch(status: &BuildStatus) -> Arc<SwapGate> {
        let gate = Arc::new(SwapGate::default());
        gates()
            .lock()
            .unwrap()
            .insert(status as *const _ as usize, gate.clone());
        gate
    }

    pub(super) fn at_swap_batch(status: &BuildStatus) {
        let gate = gates()
            .lock()
            .unwrap()
            .remove(&(status as *const _ as usize));
        if let Some(gate) = gate {
            let mut state = gate.state.lock().unwrap();
            state.0 = true;
            while !state.1 {
                state = gate.changed.wait(state).unwrap();
            }
        }
    }
}

/// Remove work files in `dir` (and their journals) that no source uses:
/// those for which `keep` is false, and that weren't touched for `grace`.
/// Each is removed once no build holds it.
pub(crate) async fn clean_dir(
    dir: &Path,
    grace: std::time::Duration,
    keep: impl Fn(&Path) -> bool,
) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !name.ends_with(".prebuild") {
            continue;
        }
        if keep(&path) {
            continue;
        }
        let modified = [path.clone(), super::crash::journal_path(&path)]
            .iter()
            .filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
            .max();
        let idle = modified
            .and_then(|m| m.elapsed().ok())
            .unwrap_or(std::time::Duration::MAX);
        if idle < grace {
            continue;
        }
        let lock = super::crash::work_lock(&path);
        let _held = lock.lock().await;
        if super::crash::remove_unless_in_use(&path, true) == super::crash::Removal::Removed {
            removed += 1;
        }
    }
    // Journals whose work file is gone (a disabled pre-build) go too.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.to_string_lossy();
            if let Some(work) = name.strip_suffix(".json") {
                let work = PathBuf::from(work);
                let idle = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .unwrap_or(std::time::Duration::MAX);
                if !work.exists() && !keep(&work) && idle >= grace {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    removed
}

/// The work file of a build, shared by the build's writer and its swap.
pub(crate) type Shared = Arc<tokio::sync::Mutex<MbtilesStore>>;

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "tilefeed-work-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn units_survive_a_reopen_and_another_definition_starts_over() {
        let d = dir("units");
        let path = d.join("s.build");
        let t = TileCoord { z: 3, x: 1, y: 2 };
        {
            let (store, progress) = open(&path, "fp1", "l=int", "s", "d", false).unwrap();
            assert_eq!(progress.units(), 0);
            store.begin_transaction().unwrap();
            store.put_tile(3, 1, 2, b"tile").unwrap();
            record_units(
                &store,
                &[
                    Unit::Zoom(2),
                    Unit::Chunk(t),
                    Unit::Tile(t, true),
                    Unit::Forced(t),
                ],
            )
            .unwrap();
            set_meta(&store, "scale", "4").unwrap();
            store.commit_transaction().unwrap();
            // A batch not committed when the process dies is not finished.
            store.begin_transaction().unwrap();
            record_units(&store, &[Unit::Zoom(3)]).unwrap();
            // A process that dies lets go of the file. Windows can't remove
            // or replace one a forgotten connection still has open, as the
            // other definition below does: closing it rolls the batch back,
            // as dying would.
            if cfg!(windows) {
                drop(store);
            } else {
                std::mem::forget(store);
            }
        }
        let (store, progress) = open(&path, "fp1", "l=int", "s", "d", false).unwrap();
        assert_eq!(progress.zooms, HashSet::from([2]));
        assert!(progress.chunks.contains(&t) && progress.forced.contains(&t));
        assert_eq!(progress.tiles.get(&t), Some(&true));
        assert_eq!(progress.scale, Some(4.0));
        assert!(store.get_tile(3, 1, 2).unwrap().is_some());
        drop(store);

        let (store, progress) = open(&path, "fp2", "l=int", "s", "d", false).unwrap();
        assert_eq!(progress.units(), 0, "another definition: discarded");
        assert!(store.get_tile(3, 1, 2).unwrap().is_none());
        drop(store);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_work_file_of_other_id_types_starts_over() {
        // The same definition, but a layer's id column changed from an
        // integer to a uuid: its tiles carry the other kind of ids.
        let d = dir("ids");
        let path = d.join("s.build");
        {
            let (store, _) = open(&path, "fp", "l=int", "s", "d", false).unwrap();
            store.put_tile(3, 1, 2, b"tile").unwrap();
            record_units(&store, &[Unit::Zoom(3)]).unwrap();
        }
        let (store, progress) = open(&path, "fp", "l=hash:uuid", "s", "d", false).unwrap();
        assert_eq!(progress.units(), 0, "other id types: discarded");
        assert!(store.get_tile(3, 1, 2).unwrap().is_none());
        drop(store);
        let (_, progress) = open(&path, "fp", "l=hash:uuid", "s", "d", false).unwrap();
        assert_eq!(progress.units(), 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_damaged_work_file_is_discarded() {
        let d = dir("damaged");
        let path = d.join("s.build");
        {
            let (store, _) = open(&path, "fp", "l=int", "s", "d", false).unwrap();
            store.begin_transaction().unwrap();
            for x in 0..200 {
                store.put_tile(8, x, 0, &[7u8; 3000]).unwrap();
            }
            record_units(&store, &[Unit::Zoom(8)]).unwrap();
            store.commit_transaction().unwrap();
            store.checkpoint().unwrap();
        }
        // Scribble over the middle of the file.
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        for b in &mut bytes[mid..mid + 8192] {
            *b = 0xA5;
        }
        std::fs::write(&path, bytes).unwrap();
        let (store, progress) = open(&path, "fp", "l=int", "s", "d", false).unwrap();
        assert_eq!(progress.units(), 0);
        assert_eq!(store.tile_count().unwrap(), 0);
        drop(store);
        // Not SQLite at all
        std::fs::write(&path, b"not a database").unwrap();
        let (_, progress) = open(&path, "fp", "l=int", "s", "d", false).unwrap();
        assert_eq!(progress.units(), 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_finished_generation_is_moved_into_place_without_its_tables() {
        let d = dir("finish");
        let work = d.join("out.mbtiles.build");
        let target = d.join("out.mbtiles");
        // Not a database: replaced, with what was beside it.
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(d.join("out.mbtiles-wal"), b"stale").unwrap();
        let (store, _) = open(&work, "fp", "l=int", "s", "d", false).unwrap();
        store.put_tile(0, 0, 0, b"t").unwrap();
        finish_into(store, &work, &target.to_string_lossy()).unwrap();
        assert!(!work.exists() && !d.join("out.mbtiles-wal").exists());
        let done = MbtilesStore::open(&target.to_string_lossy()).unwrap();
        assert_eq!(done.tile_count().unwrap(), 1);
        let tables: i64 = done
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'tilefeed_build%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A work file with a page of its tiles scribbled over.
    fn damaged_work(d: &Path, name: &str) -> (MbtilesStore, PathBuf) {
        let work = d.join(name);
        {
            let (store, _) = open(&work, "fp", "l=int", "s", "d", false).unwrap();
            store.begin_transaction().unwrap();
            for x in 0..512 {
                store.put_tile(9, x, 0, &[7u8; 2048]).unwrap();
            }
            store.commit_transaction().unwrap();
            store.checkpoint().unwrap();
        }
        let mut bytes = std::fs::read(&work).unwrap();
        let mid = bytes.len() / 2 / 4096 * 4096;
        for b in &mut bytes[mid..mid + 4096] {
            *b = 0xA5;
        }
        std::fs::write(&work, bytes).unwrap();
        // Damaged after it was opened: as a build holds it.
        let store = MbtilesStore::open(&work.to_string_lossy()).unwrap();
        (store, work)
    }

    #[test]
    fn a_damaged_work_file_never_reaches_or_removes_the_output() {
        let d = dir("finish-bad-work");
        let target = d.join("out.mbtiles");
        let path = target.to_string_lossy().to_string();
        // No output yet: none is made from it.
        let (store, work) = damaged_work(&d, "out.mbtiles.build");
        finish_into(store, &work, &path).unwrap_err();
        assert!(!target.exists(), "a damaged work file was moved into place");

        // A sound output, served.
        {
            let old = MbtilesStore::create(&path).unwrap();
            old.write_default_metadata("s", "d").unwrap();
            old.put_tile(0, 0, 0, b"old").unwrap();
            old.checkpoint().unwrap();
        }
        let before = std::fs::read(&target).unwrap();
        let (store, work) = damaged_work(&d, "out.mbtiles.build");
        let e = finish_into(store, &work, &path).unwrap_err();
        assert!(format!("{e:#}").contains("is damaged"), "{e:#}");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            before,
            "the output changed"
        );
        let served = MbtilesStore::open(&path).unwrap();
        served.check_integrity().unwrap();
        assert_eq!(served.get_tile(0, 0, 0).unwrap().unwrap(), b"old");
        drop(served);
        // The next build starts afresh.
        assert!(!work.exists());
        let (_, progress) = open(&work, "fp", "l=int", "s", "d", false).unwrap();
        assert_eq!(progress.units(), 0);
        MbtilesStore::remove_files(&work.to_string_lossy());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_finished_generation_replaces_a_damaged_output() {
        let d = dir("finish-damaged");
        let target = d.join("out.mbtiles");
        let path = target.to_string_lossy().to_string();
        let finish = |name: &str| {
            let work = d.join(format!("{name}.build"));
            let (store, _) = open(&work, "fp", "l=int", "s", "d", false).unwrap();
            store.put_tile(0, 0, 0, b"new").unwrap();
            finish_into(store, &work, &path).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            assert!(!work.exists());
            let done = MbtilesStore::open(&path).unwrap();
            done.check_integrity().unwrap();
            assert_eq!(done.get_tile(0, 0, 0).unwrap().unwrap(), b"new", "{name}");
        };
        // Cut short: the pages past its end are gone.
        {
            let old = MbtilesStore::create(&path).unwrap();
            old.begin_transaction().unwrap();
            for x in 0..512 {
                old.put_tile(9, x, 0, &[7u8; 2048]).unwrap();
            }
            old.commit_transaction().unwrap();
            old.checkpoint().unwrap();
        }
        let len = std::fs::metadata(&target).unwrap().len();
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .unwrap();
        f.set_len(len / 2).unwrap();
        drop(f);
        finish("truncated");
        // Tiles, but no metadata table.
        MbtilesStore::remove_files(&path);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
                 INSERT INTO tiles VALUES (0, 0, 0, x'01');",
            )
            .unwrap();
        finish("no metadata");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_finished_generation_never_replaces_a_file_another_connection_holds() {
        let d = dir("finish-busy");
        let work = d.join("out.mbtiles.build");
        let target = d.join("out.mbtiles");
        let path = target.to_string_lossy().to_string();
        MbtilesStore::create(&path)
            .unwrap()
            .put_tile(0, 0, 0, b"old")
            .unwrap();
        // Another process, mid-write.
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch("BEGIN IMMEDIATE; UPDATE tiles SET tile_data = CAST('theirs' AS BLOB);")
            .unwrap();
        let (store, _) = open(&work, "fp", "l=int", "s", "d", false).unwrap();
        store.put_tile(0, 0, 0, b"new").unwrap();
        let e = finish_into(store, &work, &path).unwrap_err();
        assert!(crate::mbtiles::is_busy(&e), "{e:#}");
        // The tiles wait in the work file; the file served is the same.
        assert!(work.exists());
        writer.execute_batch("COMMIT").unwrap();
        let same = MbtilesStore::open(&path).unwrap();
        assert_eq!(same.get_tile(0, 0, 0).unwrap().unwrap(), b"theirs");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_finished_generation_goes_into_a_file_a_server_has_open() {
        let d = dir("finish-live");
        let work = d.join("out.mbtiles.build");
        let target = d.join("out.mbtiles");
        let path = target.to_string_lossy().to_string();
        // A `serve` has the old file open, mid-WAL.
        let old = MbtilesStore::create(&path).unwrap();
        old.put_tile(0, 0, 0, b"old").unwrap();
        let served = MbtilesStore::open(&path).unwrap();
        let version = |s: &MbtilesStore| -> i64 {
            s.conn()
                .query_row("PRAGMA data_version", [], |r| r.get(0))
                .unwrap()
        };
        let before = version(&served);
        assert_eq!(served.get_tile(0, 0, 0).unwrap().unwrap(), b"old");

        let (store, _) = open(&work, "fp", "l=int", "s", "d", false).unwrap();
        store.put_tile(0, 0, 0, b"new").unwrap();
        store.put_tile(1, 1, 1, b"new").unwrap();
        finish_into(store, &work, &path).unwrap();
        assert!(!work.exists());

        // The open connection sees the new tiles, in the same file...
        assert_ne!(version(&served), before);
        assert_eq!(served.get_tile(0, 0, 0).unwrap().unwrap(), b"new");
        assert_eq!(served.tile_count().unwrap(), 2);
        // ...which its updates still reach.
        served.put_tile(2, 0, 0, b"update").unwrap();
        drop((old, served));
        let reopened = MbtilesStore::open(&path).unwrap();
        assert_eq!(reopened.tile_count().unwrap(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_swap_keeps_tiles_already_served_and_skips_dirty_ones() {
        let d = dir("swap");
        let (work, _) = open(&d.join("w.prebuild"), "fp", "l=int", "s", "d", false).unwrap();
        for x in 0..3 {
            work.put_tile(1, x % 2, x / 2, b"built").unwrap();
        }
        let live = MbtilesStore::create(&d.join("live.mbtiles").to_string_lossy()).unwrap();
        live.put_tile(1, 0, 0, b"rendered").unwrap();
        let live = tokio::sync::Mutex::new(live);
        let status = BuildStatus::new(0, 1);
        // Tile 1/1/0 is the north-east quarter.
        status.mark_dirty(&[crate::postgis::Bounds {
            min_lon: 90.0,
            min_lat: 45.0,
            max_lon: 90.0,
            max_lat: 45.0,
        }]);
        assert_eq!(swap_into(&work, &live, &status).unwrap(), 1);
        let live = live.into_inner();
        assert_eq!(live.get_tile(1, 0, 0).unwrap().unwrap(), b"rendered");
        assert!(live.get_tile(1, 1, 0).unwrap().is_none(), "dirty");
        assert_eq!(live.get_tile(1, 0, 1).unwrap().unwrap(), b"built");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_swap_commit_leaves_the_live_store_writable() {
        let d = dir("swap-fail");
        let (work, _) = open(&d.join("w.prebuild"), "fp", "l=int", "s", "d", false).unwrap();
        work.put_tile(1, 0, 0, b"built").unwrap();
        let live = MbtilesStore::create(&d.join("live.mbtiles").to_string_lossy()).unwrap();
        // Make the commit fail: each tile inserted adds a row whose deferred
        // foreign key is checked only at COMMIT, and fails.
        live.conn()
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE child (id INTEGER REFERENCES parent (id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER failing AFTER INSERT ON tiles BEGIN INSERT INTO child VALUES (42); END;",
            )
            .unwrap();
        let live = tokio::sync::Mutex::new(live);
        let status = BuildStatus::new(0, 1);
        let e = swap_into(&work, &live, &status).unwrap_err();
        assert!(format!("{e:#}").contains("FOREIGN KEY"), "{e:#}");
        let live = live.into_inner();
        assert!(live.conn().is_autocommit(), "left inside the transaction");
        live.conn().execute_batch("DROP TRIGGER failing").unwrap();
        live.put_tile(2, 0, 0, b"update").unwrap();
        assert!(live.get_tile(1, 0, 0).unwrap().is_none(), "rolled back");
        let _ = std::fs::remove_dir_all(&d);
    }
}
