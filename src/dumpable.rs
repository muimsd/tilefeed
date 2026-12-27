//! Keeps tilefeed's own /proc files out of reach of other processes of its
//! user, on Linux.
//!
//! The kernel lets any process with the same uid read `/proc/<pid>/environ`
//! (where `TILEFEED_ADMIN_TOKEN`, a `password_env` variable or
//! `TILES_DATABASE__PASSWORD` sit) as long as the target is dumpable; Yama's
//! `ptrace_scope = 1` limits attaching and `/proc/<pid>/mem`, not `environ`.
//! A process that isn't dumpable (`prctl(PR_SET_DUMPABLE, 0)`) has its /proc
//! files owned by root and refused to anyone without `CAP_SYS_PTRACE` (which a
//! container's root doesn't have by default), can't be attached to by a
//! debugger or profiler of the same uid, and leaves no core dump (unless
//! `fs.suid_dumpable` is 2, and then one only root reads).
//!
//! What it doesn't cover: root with `CAP_SYS_PTRACE`, anyone who can read the
//! config file or `.env`, and the programs tilefeed starts. execve makes an
//! ordinary program dumpable again, so Tippecanoe, ogr2ogr, `aws` and a
//! `[publish]` command have /proc files of their own, readable as before;
//! `child_env.rs` leaves tilefeed's secrets out of their environment.
//!
//! What tilefeed reads of itself still answers: `/proc/self/cgroup`,
//! `/proc/meminfo` and `/sys/fs/cgroup` (`memory/sysmem.rs`), and what std,
//! tokio and rayon read (`status`, `mountinfo`, `cgroup` for the CPU count;
//! `exe`, `fd`: links the kernel lets a process follow of itself). Not its own
//! `environ` (0400, now root's) as a uid other than root; nothing reads it,
//! the environment is in memory (`std::env`). Between fork and exec a child
//! is still not dumpable, so its `/proc/self` is root's too: nothing there may
//! write `/proc/self/oom_score_adj` or the like (tilefeed has no `pre_exec`).
//!
//! `TILEFEED_DUMPABLE=1` in the process's environment keeps the process
//! dumpable, for core dumps or attaching a debugger or profiler. It is read
//! before `.env` is, so a `.env` file can't set it.

/// The variable that keeps the process dumpable when set to `1`.
pub(crate) const OPT_OUT: &str = "TILEFEED_DUMPABLE";

/// What [`forbid_dumps`] did, logged once logging is up.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// The process is no longer dumpable.
    NotDumpable,
    /// `TILEFEED_DUMPABLE=1`: left dumpable.
    OptedOut,
    /// `TILEFEED_DUMPABLE` holds something other than `1`; ignored.
    UnknownOptOut(String),
    /// prctl failed; the process runs as before.
    Failed(std::io::Error),
    /// Not Linux: nothing to do.
    Unsupported,
}

/// Make this process not dumpable, unless `TILEFEED_DUMPABLE=1`. First thing
/// in main, before `.env`, the config or any secret is read and before any
/// thread or child exists. Never fails: what happened is returned for
/// [`log`], which runs once logging is set up.
pub(crate) fn forbid_dumps() -> Outcome {
    if !cfg!(target_os = "linux") {
        return Outcome::Unsupported;
    }
    let unknown = match std::env::var_os(OPT_OUT) {
        Some(v) if v == "1" => return Outcome::OptedOut,
        Some(v) if !v.is_empty() && v != "0" => Some(v.to_string_lossy().into_owned()),
        _ => None,
    };
    match (set_not_dumpable(), unknown) {
        (Err(e), _) => Outcome::Failed(e),
        (Ok(()), Some(v)) => Outcome::UnknownOptOut(v),
        (Ok(()), None) => Outcome::NotDumpable,
    }
}

/// Reports what [`forbid_dumps`] did.
pub(crate) fn log(outcome: &Outcome) {
    match outcome {
        Outcome::NotDumpable | Outcome::Unsupported => {}
        Outcome::OptedOut => tracing::warn!(
            "{OPT_OUT}=1: the process stays dumpable, so processes of its user can read \
             its environment in /proc and it can leave core dumps"
        ),
        Outcome::UnknownOptOut(v) => tracing::warn!(
            "{OPT_OUT}={v:?} ignored (only 1 keeps the process dumpable); it is not dumpable"
        ),
        Outcome::Failed(e) => tracing::warn!(
            "couldn't make the process non-dumpable (prctl PR_SET_DUMPABLE): {e}; \
             processes of its user can read its environment in /proc"
        ),
    }
}

#[cfg(target_os = "linux")]
fn set_not_dumpable() -> std::io::Result<()> {
    // SAFETY: prctl(PR_SET_DUMPABLE) takes plain integers and touches no
    // memory of ours.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn set_not_dumpable() -> std::io::Result<()> {
    Ok(())
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    #[test]
    fn elsewhere_it_does_nothing() {
        assert!(matches!(super::forbid_dumps(), super::Outcome::Unsupported));
        assert!(super::set_not_dumpable().is_ok());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{forbid_dumps, Outcome, OPT_OUT};
    use std::os::unix::fs::MetadataExt;
    use std::process::{Command, Stdio};

    /// Set in the re-run test binary: which check it runs.
    const CHILD: &str = "TILEFEED_DUMPABLE_TEST_CHILD";
    /// A variable of the re-run process's environment, and its value: what a
    /// reader of its `environ` would see.
    const MARKER: &str = "TILEFEED_DUMPABLE_TEST_MARKER";
    const MARKER_VALUE: &str = "marker-in-the-environment";

    fn dumpable() -> i32 {
        // SAFETY: PR_GET_DUMPABLE takes no pointers.
        unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) }
    }

    fn euid() -> u32 {
        // SAFETY: geteuid has no arguments and can't fail.
        unsafe { libc::geteuid() }
    }

    /// `cat /proc/<pid>/environ` from a child with an empty environment:
    /// whether it read it, and what it printed.
    fn cat_environ(pid: u32) -> (bool, String) {
        let out = Command::new("cat")
            .arg(format!("/proc/{pid}/environ"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = if out.status.success() {
            &out.stdout
        } else {
            &out.stderr
        };
        (
            out.status.success(),
            String::from_utf8_lossy(text).into_owned(),
        )
    }

    /// Runs this test binary again, only the test `test`, with `CHILD=mode`
    /// (and the opt-out variable as given), since making a process
    /// non-dumpable can't be undone. Returns its stdout once it passed.
    fn rerun(test: &str, mode: &str, opt_out: Option<&str>) -> String {
        // "tilefeed::dumpable::tests" → "dumpable::tests::<test>".
        let path = module_path!().split_once("::").unwrap().1;
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            &format!("{path}::{test}"),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, mode)
        .env(MARKER, MARKER_VALUE)
        .env_remove(OPT_OUT)
        .stdin(Stdio::null());
        if let Some(v) = opt_out {
            cmd.env(OPT_OUT, v);
        }
        let out = cmd.output().unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(out.status.success(), "{stdout}\n{stderr}");
        assert!(
            stdout.contains(&format!("dumpable test {mode}: all checks passed")),
            "the checks didn't run: {stdout}\n{stderr}"
        );
        stdout
    }

    #[test]
    fn processes_of_its_user_cant_read_its_environment() {
        match std::env::var(CHILD).as_deref() {
            Ok("forbid") => forbidden(),
            Ok(_) => {}
            Err(_) => {
                rerun(
                    "processes_of_its_user_cant_read_its_environment",
                    "forbid",
                    None,
                );
            }
        }
    }

    #[test]
    fn the_opt_out_keeps_it_readable() {
        match std::env::var(CHILD).as_deref() {
            Ok("opt-out") => opted_out(),
            Ok(_) => {}
            Err(_) => {
                rerun("the_opt_out_keeps_it_readable", "opt-out", Some("1"));
            }
        }
    }

    #[test]
    fn another_opt_out_value_is_ignored() {
        match std::env::var(CHILD).as_deref() {
            Ok("other-value") => {
                let outcome = forbid_dumps();
                assert!(
                    matches!(&outcome, Outcome::UnknownOptOut(v) if v == "yes"),
                    "{outcome:?}"
                );
                assert_eq!(dumpable(), 0);
                let (read, text) = cat_environ(std::process::id());
                assert!(!read && !text.contains(MARKER_VALUE), "{text}");
                println!("dumpable test other-value: all checks passed");
            }
            Ok(_) => {}
            Err(_) => {
                rerun(
                    "another_opt_out_value_is_ignored",
                    "other-value",
                    Some("yes"),
                );
            }
        }
    }

    /// In the re-run process: before the call a process of the same uid reads
    /// the environment, after it is refused, and what tilefeed reads of itself
    /// still answers.
    fn forbidden() {
        let me = std::process::id();
        let root = euid() == 0;
        let room_before = crate::memory::sysmem::read(std::path::Path::new("/"));
        let cpus_before = std::thread::available_parallelism().ok();

        // Before: a child of the same uid reads it (root without
        // CAP_SYS_PTRACE too).
        assert_eq!(dumpable(), 1);
        let (read, text) = cat_environ(me);
        assert!(
            read && text.contains(MARKER_VALUE),
            "a child reads the environment before: {text}"
        );

        let outcome = forbid_dumps();
        assert!(matches!(outcome, Outcome::NotDumpable), "{outcome:?}");
        assert_eq!(dumpable(), 0);

        // After: refused, to a child and to a shell reading it as $PPID.
        let (read, text) = cat_environ(me);
        assert!(
            !read && !text.contains(MARKER_VALUE),
            "a child still reads it: {text}"
        );
        assert!(text.contains("Permission denied"), "{text}");
        let out = Command::new("sh")
            .args(["-c", "cat /proc/$PPID/environ"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            !out.status.success() && !String::from_utf8_lossy(&out.stdout).contains(MARKER_VALUE)
        );
        if !root {
            let uid = std::fs::metadata(format!("/proc/{me}/environ"))
                .unwrap()
                .uid();
            assert_eq!(uid, 0, "its /proc files are root's");
        }

        // What tilefeed, std, tokio and rayon read of themselves still
        // answers.
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        assert!(status.contains("VmRSS:"), "{status}");
        for file in ["cgroup", "mountinfo", "stat", "statm", "limits"] {
            assert!(
                std::fs::read(format!("/proc/self/{file}")).is_ok(),
                "/proc/self/{file}"
            );
        }
        assert!(std::fs::read("/proc/meminfo").is_ok());
        assert_eq!(
            std::env::current_exe().unwrap(),
            std::fs::read_link(format!("/proc/{me}/exe")).unwrap()
        );
        assert!(std::fs::read_dir("/proc/self/fd").unwrap().count() > 0);
        assert_eq!(
            crate::memory::sysmem::read(std::path::Path::new("/")).is_some(),
            room_before.is_some(),
            "the memory room ({room_before:?}) still reads"
        );
        assert_eq!(std::thread::available_parallelism().ok(), cpus_before);
        // Its own environ is now root's (0400), so as another uid it can't
        // read it; nothing in tilefeed does, the environment is in memory.
        if !root {
            assert!(std::fs::read("/proc/self/environ").is_err());
        }
        assert_eq!(std::env::var(MARKER).as_deref(), Ok(MARKER_VALUE));

        // A child is dumpable again once it runs its program: it reads its
        // own environment, and tilefeed reads its /proc files.
        let out = Command::new("cat")
            .arg("/proc/self/environ")
            .env_clear()
            .env("ONLY", "this")
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ONLY=this\0");
        let mut sleeper = Command::new("sleep")
            .arg("30")
            .env_clear()
            .env("CHILD_VAR", "x")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let pid = sleeper.id();
        let environ = std::fs::read(format!("/proc/{pid}/environ"));
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"));
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        assert!(String::from_utf8_lossy(&environ.unwrap()).contains("CHILD_VAR=x"));
        assert!(status.unwrap().contains("VmRSS:"));

        // Between fork and exec it is not: its /proc/self is root's, so a
        // pre_exec hook can't write /proc/self/oom_score_adj.
        if !root {
            use std::os::unix::process::CommandExt;
            let mut cmd = Command::new("true");
            // SAFETY: only open and close (async-signal-safe) between fork and
            // exec.
            unsafe {
                cmd.pre_exec(|| {
                    let path = b"/proc/self/oom_score_adj\0";
                    let fd = libc::open(path.as_ptr().cast(), libc::O_WRONLY);
                    if fd >= 0 {
                        libc::close(fd);
                        // The spawn fails with this: it could open it.
                        return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
                    }
                    Ok(())
                });
            }
            let status = cmd.status();
            assert!(
                status.as_ref().is_ok_and(|s| s.success()),
                "before exec, /proc/self/oom_score_adj should be root's: {status:?}"
            );
        }
        println!("dumpable test forbid: all checks passed (root: {root})");
    }

    /// In the re-run process with `TILEFEED_DUMPABLE=1`: still dumpable, and
    /// a child of the same uid reads its environment.
    fn opted_out() {
        let outcome = forbid_dumps();
        assert!(matches!(outcome, Outcome::OptedOut), "{outcome:?}");
        assert_eq!(dumpable(), 1);
        let (read, text) = cat_environ(std::process::id());
        assert!(
            read && text.contains(MARKER_VALUE),
            "with the opt-out a child reads it: {text}"
        );
        println!("dumpable test opt-out: all checks passed");
    }
}
