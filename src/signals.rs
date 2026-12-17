use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicI32, Ordering},
};

use anyhow::Result;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGUSR1};

/// SIGINT, SIGTERM and SIGHUP ask xt to stop the run; SIGUSR1 says a newer
/// identical request replaced this one while it waited.
pub struct Signals {
    stop: Arc<AtomicI32>,
    replaced: Arc<AtomicBool>,
}

static STOP: OnceLock<Arc<AtomicI32>> = OnceLock::new();

/// Has xt been asked to stop? For code that has no `Signals` at hand, such as
/// a retry's wait or a child process being supervised.
pub fn stopping() -> bool {
    STOP.get().is_some_and(|s| stop_reason(s) != 0)
        || WORKER_STOP.with(|cell| {
            cell.get().is_some_and(|(stop, cancel)| {
                let mut control = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
                // A one-shot worker holds stdin open after the request. EOF means the client went away.
                // SAFETY: the descriptor is valid for the duration of poll.
                stop.load(Ordering::Relaxed)
                    || cancel.try_exists().unwrap_or(true)
                    || unsafe { libc::poll(&mut control, 1, 0) } > 0
            })
        })
}

thread_local! {
    static WORKER_STOP:std::cell::OnceCell<(Arc<AtomicBool>,std::path::PathBuf)>=const{std::cell::OnceCell::new()};
    static SHARD_STOP: std::cell::OnceCell<std::path::PathBuf> = const {std::cell::OnceCell::new()};
}

pub(crate) fn watch_worker(stop: Arc<AtomicBool>, cancel: std::path::PathBuf) {
    WORKER_STOP.with(|cell| cell.set((stop, cancel)).unwrap());
}

/// Each part runs on its own short-lived worker thread.
pub fn watch_part(path: std::path::PathBuf) {
    SHARD_STOP.with(|p| p.set(path).unwrap());
}

fn stop_reason(stop: &AtomicI32) -> i32 {
    if crate::state::request::cancelled() || SHARD_STOP.with(|p| p.get().is_some_and(|path| path.exists())) {
        return SIGTERM;
    }
    if stop.load(Ordering::SeqCst) == 0 && crate::identity::agent::revoked() {
        eprintln!("xt: agent grant changed, expired or revoked, stopping run");
        let _ = stop.compare_exchange(0, SIGTERM, Ordering::SeqCst, Ordering::SeqCst);
    }
    stop.load(Ordering::SeqCst)
}

impl Signals {
    pub fn install() -> Result<Signals> {
        let stop = Arc::new(AtomicI32::new(0));
        let replaced = Arc::new(AtomicBool::new(false));
        for sig in [SIGINT, SIGTERM, SIGHUP] {
            let stop = Arc::clone(&stop);
            // SAFETY: the handler only stores to an atomic.
            unsafe {
                signal_hook::low_level::register(sig, move || stop.store(sig, Ordering::SeqCst))?;
            }
        }
        signal_hook::flag::register(SIGUSR1, Arc::clone(&replaced))?;
        let _ = STOP.set(Arc::clone(&stop));
        Ok(Signals { stop, replaced })
    }

    /// The signal that asked xt to stop, if one did.
    pub fn stop(&self) -> Option<i32> {
        match stop_reason(&self.stop) {
            0 => None,
            sig => Some(sig),
        }
    }

    pub fn replaced(&self) -> bool {
        self.replaced.load(Ordering::SeqCst)
    }
}
