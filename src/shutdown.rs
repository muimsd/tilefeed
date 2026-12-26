//! Stopping on SIGINT (Ctrl+C) or SIGTERM.
//!
//! One task, started with the process ([`install`]), owns the signal
//! handlers for its whole life and records the first signal; every step of
//! startup and the main loop races [`requested`] (or checks
//! [`is_requested`]). A signal is never lost between steps: once tokio has
//! taken over a signal, nothing else would see it while no step waited. A
//! second signal exits at once.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::OnceLock;
use tokio::sync::watch;
use tracing::{info, warn};

/// The signal that asked to stop, 0 before one did.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

fn flag() -> &'static watch::Sender<bool> {
    static FLAG: OnceLock<watch::Sender<bool>> = OnceLock::new();
    FLAG.get_or_init(|| watch::channel(false).0)
}

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

fn name(signal: i32) -> &'static str {
    match signal {
        SIGINT => "Ctrl+C (SIGINT)",
        SIGTERM => "SIGTERM",
        _ => "a signal",
    }
}

/// Take over SIGINT and SIGTERM for the rest of the process. Call once,
/// from inside the runtime, before anything waits on [`requested`].
pub fn install() {
    let mut signals = Signals::new();
    tokio::spawn(async move {
        let first = signals.next().await;
        info!("Received {}, shutting down...", name(first));
        request(first);
        let second = signals.next().await;
        warn!("Received {} again; exiting now", name(second));
        std::process::exit(128 + second);
    });
}

/// Both handlers, registered once: a signal arriving while nothing awaits
/// them is kept for the next wait.
struct Signals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Self {
                interrupt: signal(SignalKind::interrupt())
                    .expect("failed to install the SIGINT handler"),
                terminate: signal(SignalKind::terminate())
                    .expect("failed to install the SIGTERM handler"),
            }
        }
        #[cfg(not(unix))]
        Self {}
    }

    async fn next(&mut self) -> i32 {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => SIGINT,
                _ = self.terminate.recv() => SIGTERM,
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c()
                .await
                .expect("failed to listen for Ctrl+C");
            SIGINT
        }
    }
}

/// Ask to stop, as `signal` would.
pub fn request(signal: i32) {
    let _ = SIGNAL.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
    flag().send_replace(true);
}

pub fn is_requested() -> bool {
    *flag().borrow()
}

/// The flag, for a task that winds down by itself when it turns true.
pub fn subscribe() -> watch::Receiver<bool> {
    flag().subscribe()
}

/// Resolves once stopping was asked for (at once if it already was).
pub async fn requested() {
    let mut rx = flag().subscribe();
    let _ = rx.wait_for(|stop| *stop).await;
}

/// What the signal that stopped the process was, for a log line.
pub fn signal_name() -> &'static str {
    name(SIGNAL.load(Ordering::SeqCst))
}

/// The exit status of a run stopped by a signal: 128 + its number (130
/// for SIGINT, 143 for SIGTERM), as a shell reports one.
pub fn exit_code() -> i32 {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => 1,
        signal => 128 + signal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_request_before_anyone_waits_is_kept() {
        // The flag is process-wide: this test only ever sets it.
        request(SIGTERM);
        assert!(is_requested());
        tokio::time::timeout(std::time::Duration::from_secs(1), requested())
            .await
            .expect("a request made earlier resolves at once");
        // The first signal is the one that counts.
        request(SIGINT);
        assert_eq!(exit_code(), 143);
        assert_eq!(signal_name(), "SIGTERM");
    }
}
