//! How much memory the system can still give the process: on Linux the
//! cgroup's limit less its working set (v2 `memory.max` minus
//! `memory.current`, else v1 `memory.limit_in_bytes` minus
//! `memory.usage_in_bytes`, each less the inactive page cache in
//! `memory.stat`, which the kernel reclaims before it runs out, as the
//! kubelet counts it) and the kernel's `MemAvailable`, whichever is
//! smaller. Elsewhere, unknown.
//!
//! Reading these is a few small file reads; the result is kept for a moment
//! so a build checking between chunks of tiles doesn't reread them each time.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What limits the process, and how much more it can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SystemRoom {
    pub bytes: u64,
    pub source: RoomSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoomSource {
    Cgroup,
    MemAvailable,
}

impl RoomSource {
    pub fn as_str(self) -> &'static str {
        match self {
            RoomSource::Cgroup => "cgroup",
            RoomSource::MemAvailable => "MemAvailable",
        }
    }
}

/// How long a reading is reused.
const TTL: Duration = Duration::from_millis(500);

static CACHE: Mutex<Option<(Instant, Option<SystemRoom>)>> = Mutex::new(None);

/// The memory the system can still give this process, `None` where that
/// can't be read (not Linux, or no cgroup limit and no `/proc/meminfo`).
pub(crate) fn room() -> Option<SystemRoom> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, room)) = *cache {
        if at.elapsed() < TTL {
            return room;
        }
    }
    let room = read(Path::new("/"));
    *cache = Some((Instant::now(), room));
    room
}

/// [`room`] under `root` (`/` in production, a directory in tests),
/// uncached.
pub(crate) fn read(root: &Path) -> Option<SystemRoom> {
    let cgroup = cgroup_room(root).map(|bytes| SystemRoom {
        bytes,
        source: RoomSource::Cgroup,
    });
    let meminfo = std::fs::read_to_string(root.join("proc/meminfo"))
        .ok()
        .and_then(|s| mem_available(&s))
        .map(|bytes| SystemRoom {
            bytes,
            source: RoomSource::MemAvailable,
        });
    match (cgroup, meminfo) {
        (Some(c), Some(m)) => Some(if c.bytes <= m.bytes { c } else { m }),
        (c, m) => c.or(m),
    }
}

/// `MemAvailable` from `/proc/meminfo`, in bytes.
fn mem_available(meminfo: &str) -> Option<u64> {
    meminfo.lines().find_map(|line| {
        let rest = line.strip_prefix("MemAvailable:")?;
        let kb: u64 = rest.trim().trim_end_matches("kB").trim().parse().ok()?;
        Some(kb.saturating_mul(1024))
    })
}

/// The process's cgroup directories to look in: its own (from
/// `/proc/self/cgroup`) and its parents, whose limits hold it too, up to the
/// mount's root (inside a container the cgroup namespace usually makes them
/// the same).
fn cgroup_dirs(root: &Path, v1: bool) -> Vec<PathBuf> {
    let base = if v1 {
        root.join("sys/fs/cgroup/memory")
    } else {
        root.join("sys/fs/cgroup")
    };
    let mut dirs = Vec::new();
    if let Ok(s) = std::fs::read_to_string(root.join("proc/self/cgroup")) {
        for line in s.lines() {
            // v2: "0::/path"; v1: "N:memory:/path" (or with other controllers)
            let mut parts = line.splitn(3, ':');
            let (_, controllers, path) = match (parts.next(), parts.next(), parts.next()) {
                (Some(a), Some(b), Some(c)) => (a, b, c),
                _ => continue,
            };
            let ours = if v1 {
                controllers.split(',').any(|c| c == "memory")
            } else {
                controllers.is_empty()
            };
            if ours {
                let mut rel = Path::new(path.trim_start_matches('/'));
                while !rel.as_os_str().is_empty() {
                    dirs.push(base.join(rel));
                    rel = rel.parent().unwrap_or(Path::new(""));
                }
            }
        }
    }
    dirs.push(base);
    dirs
}

fn read_u64(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A field of a cgroup's `memory.stat` (`key value` lines), 0 when absent.
fn stat_field(dir: &Path, key: &str) -> u64 {
    std::fs::read_to_string(dir.join("memory.stat"))
        .ok()
        .and_then(|s| {
            s.lines().find_map(|line| {
                let (k, v) = line.split_once(' ')?;
                (k == key).then(|| v.trim().parse().ok()).flatten()
            })
        })
        .unwrap_or(0)
}

/// Limit minus usage of the process's cgroup (the least of it and its
/// parents'), `None` without a limit.
fn cgroup_room(root: &Path) -> Option<u64> {
    let mut v2 = false;
    let mut room: Option<u64> = None;
    for dir in cgroup_dirs(root, false) {
        let Ok(max) = std::fs::read_to_string(dir.join("memory.max")) else {
            continue;
        };
        v2 = true;
        let (Ok(max), Some(current)) = (
            max.trim().parse::<u64>(),
            read_u64(&dir.join("memory.current")),
        ) else {
            // "max": no limit here
            continue;
        };
        // Writing a large file fills the page cache, which counts in
        // `memory.current` but is given back on demand.
        let used = current.saturating_sub(stat_field(&dir, "inactive_file"));
        let here = max.saturating_sub(used);
        room = Some(room.map_or(here, |r| r.min(here)));
    }
    if v2 {
        return room;
    }
    for dir in cgroup_dirs(root, true) {
        let (Some(limit), Some(usage)) = (
            read_u64(&dir.join("memory.limit_in_bytes")),
            read_u64(&dir.join("memory.usage_in_bytes")),
        ) else {
            continue;
        };
        // v1 reports "no limit" as a huge number (a page-rounded i64::MAX).
        if limit >= 1 << 62 {
            continue;
        }
        let used = usage.saturating_sub(stat_field(&dir, "total_inactive_file"));
        let here = limit.saturating_sub(used);
        room = Some(room.map_or(here, |r| r.min(here)));
    }
    room
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeRoot(PathBuf);

    impl FakeRoot {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for FakeRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fake_root(files: &[(&str, &str)]) -> FakeRoot {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tilefeed-sysmem-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for (path, contents) in files {
            let p = dir.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, contents).unwrap();
        }
        FakeRoot(dir)
    }

    const MEMINFO: &str =
        "MemTotal:       16000000 kB\nMemFree:         1000000 kB\nMemAvailable:    8000000 kB\n";

    #[test]
    fn mem_available_is_read_in_bytes() {
        assert_eq!(mem_available(MEMINFO), Some(8_000_000 * 1024));
        assert_eq!(mem_available("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn the_smaller_of_cgroup_v2_and_mem_available() {
        let root = fake_root(&[
            ("proc/meminfo", MEMINFO),
            ("proc/self/cgroup", "0::/app.slice/tilefeed\n"),
            (
                "sys/fs/cgroup/app.slice/tilefeed/memory.max",
                "2147483648\n",
            ),
            (
                "sys/fs/cgroup/app.slice/tilefeed/memory.current",
                "1073741824\n",
            ),
        ]);
        assert_eq!(
            read(root.path()),
            Some(SystemRoom {
                bytes: 1 << 30,
                source: RoomSource::Cgroup
            })
        );
        // No limit on the cgroup, one on its parent
        let root = fake_root(&[
            ("proc/meminfo", MEMINFO),
            ("proc/self/cgroup", "0::/app.slice/tilefeed\n"),
            ("sys/fs/cgroup/app.slice/tilefeed/memory.max", "max\n"),
            ("sys/fs/cgroup/app.slice/tilefeed/memory.current", "1\n"),
            ("sys/fs/cgroup/app.slice/memory.max", "1073741824\n"),
            ("sys/fs/cgroup/app.slice/memory.current", "536870912\n"),
        ]);
        assert_eq!(read(root.path()).unwrap().bytes, 512 << 20);
        // No limit on the cgroup: MemAvailable
        let root = fake_root(&[
            ("proc/meminfo", MEMINFO),
            ("proc/self/cgroup", "0::/\n"),
            ("sys/fs/cgroup/memory.max", "max\n"),
            ("sys/fs/cgroup/memory.current", "1073741824\n"),
        ]);
        assert_eq!(read(root.path()).unwrap().source, RoomSource::MemAvailable);
        // A limit above what the machine has left: MemAvailable
        let root = fake_root(&[
            ("proc/meminfo", "MemAvailable: 1024 kB\n"),
            ("sys/fs/cgroup/memory.max", "2147483648\n"),
            ("sys/fs/cgroup/memory.current", "0\n"),
        ]);
        assert_eq!(read(root.path()).unwrap().bytes, 1024 * 1024);
    }

    #[test]
    fn cgroup_v1_and_nothing_at_all() {
        let root = fake_root(&[
            (
                "proc/self/cgroup",
                "4:memory:/docker/abc\n3:cpu,cpuacct:/docker/abc\n",
            ),
            (
                "sys/fs/cgroup/memory/docker/abc/memory.limit_in_bytes",
                "805306368\n",
            ),
            (
                "sys/fs/cgroup/memory/docker/abc/memory.usage_in_bytes",
                "268435456\n",
            ),
        ]);
        assert_eq!(read(root.path()).unwrap().bytes, 512 << 20);
        let root = fake_root(&[
            (
                "sys/fs/cgroup/memory/memory.limit_in_bytes",
                "9223372036854771712\n",
            ),
            ("sys/fs/cgroup/memory/memory.usage_in_bytes", "1\n"),
        ]);
        assert_eq!(read(root.path()), None);
        let root = fake_root(&[]);
        assert_eq!(read(root.path()), None);
    }

    #[test]
    fn inactive_page_cache_is_room() {
        // v2: 1.5 GB used of 2 GB, 1 GB of it inactive file cache (a large
        // MBTiles just written): 1.5 GB of room, not 0.5.
        let root = fake_root(&[
            ("proc/self/cgroup", "0::/tilefeed\n"),
            ("sys/fs/cgroup/tilefeed/memory.max", "2147483648\n"),
            ("sys/fs/cgroup/tilefeed/memory.current", "1610612736\n"),
            (
                "sys/fs/cgroup/tilefeed/memory.stat",
                "anon 536870912\nfile 1073741824\nactive_file 0\ninactive_file 1073741824\n",
            ),
        ]);
        assert_eq!(read(root.path()).unwrap().bytes, 1536 << 20);
        // v1: the hierarchy's total_inactive_file.
        let root = fake_root(&[
            ("proc/self/cgroup", "4:memory:/docker/abc\n"),
            (
                "sys/fs/cgroup/memory/docker/abc/memory.limit_in_bytes",
                "1073741824\n",
            ),
            (
                "sys/fs/cgroup/memory/docker/abc/memory.usage_in_bytes",
                "1073741824\n",
            ),
            (
                "sys/fs/cgroup/memory/docker/abc/memory.stat",
                "cache 805306368\ninactive_file 1\ntotal_inactive_file 805306368\n",
            ),
        ]);
        assert_eq!(read(root.path()).unwrap().bytes, 768 << 20);
        // More inactive cache than usage reads as none used.
        let root = fake_root(&[
            ("sys/fs/cgroup/memory.max", "1024\n"),
            ("sys/fs/cgroup/memory.current", "10\n"),
            ("sys/fs/cgroup/memory.stat", "inactive_file 20\n"),
        ]);
        assert_eq!(read(root.path()).unwrap().bytes, 1024);
    }
}
