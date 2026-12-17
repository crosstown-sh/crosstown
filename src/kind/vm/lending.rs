//! The hypervisor can be blocked on guest I/O, or the caller can stop
//! reading output. Returning the machine must not depend on either pipe.
use super::{engine::Guest, wire};
use anyhow::Result;
use std::{
    sync::mpsc::{self, RecvTimeoutError},
    time::{Duration, Instant},
};

#[derive(Default)]
struct Timer(Option<Instant>);
impl Timer {
    fn elapsed(&mut self, now: Instant, busy: bool, grace: Duration) -> bool {
        if !busy {
            self.0 = None;
            return false;
        }
        now.duration_since(*self.0.get_or_insert(now)) >= grace
    }
}

pub(super) enum Completion {
    Finished(wire::Reply),
    Preempted,
}

// Only the foreground exchange can access the pipes. It never waits on
// the child. Join the watcher before Guest::stop reaps it, so the OS cannot
// reuse its PID while the watch is active. A complete reply wins a race
// with the end of the grace period.
pub(super) fn exchange(
    vm: &mut Guest,
    channel: &wire::Channel,
    request: &[u8],
    source: Option<std::fs::File>,
    ready: impl FnOnce() -> Result<()>,
    grace: Duration,
    busy: impl Fn() -> bool + Send,
) -> Result<Completion> {
    let pid = libc::pid_t::try_from(vm.0.id())?;
    anyhow::ensure!(pid > 1, "invalid VM process");
    std::thread::scope(|scope| {
        let (stop, done) = mpsc::channel();
        let watch = std::thread::Builder::new().name("xt-lending".into()).spawn_scoped(scope, move || {
            let mut timer = Timer::default();
            while let Err(RecvTimeoutError::Timeout) = done.recv_timeout(Duration::from_millis(500)) {
                let active = busy();
                if timer.elapsed(Instant::now(), active, grace) {
                    if done.try_recv() != Err(mpsc::TryRecvError::Empty) {
                        break;
                    }
                    // SAFETY: the owned, unreaped VM child remains in scope.
                    return unsafe { libc::kill(pid, libc::SIGKILL) } == 0;
                }
            }
            false
        })?;
        let result = wire::exchange_to(vm, channel, request, source, ready);
        let _ = stop.send(());
        let yielded = watch.join().map_err(|_| anyhow::anyhow!("VM lending monitor failed"))?;
        match result {
            Ok(reply) => Ok(Completion::Finished(reply)),
            Err(e) if yielded && crate::proc::halt_of(&e).is_none() => Ok(Completion::Preempted),
            Err(e) => Err(e),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_interval_clears_the_entire_grace_timer() {
        let t = Instant::now();
        let s = Duration::from_secs;
        let mut timer = Timer::default();
        assert!(!timer.elapsed(t, true, s(60)));
        assert!(!timer.elapsed(t + s(59), false, s(60)));
        assert!(!timer.elapsed(t + s(60), true, s(60)));
        assert!(!timer.elapsed(t + s(119), true, s(60)));
        assert!(timer.elapsed(t + s(120), true, s(60)));
    }
}
