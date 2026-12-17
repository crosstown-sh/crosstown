//! Never reap the group leader until after the last signal. WNOWAIT pins
//! its PID even when the command exits with background children still alive.
use super::{Slot, WAIT, marker};
use anyhow::{Result, ensure};
use std::{
    io::{self, Read, Write},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread::sleep,
    time::{Duration, Instant},
};

#[path = "../process_group.rs"]
mod process_group;
pub(super) use process_group::exited;
pub use process_group::gone;

pub fn run(
    mut cmd: Command,
    slot: &Slot,
    stop: &AtomicBool,
    deadline: Option<Instant>,
    offer: bool,
    lease: Option<&super::lease::CommandGuard<'_>>,
    terminal: Option<&mut super::terminal::Host>,
) -> Result<i32> {
    let mut child = cmd.stdin(Stdio::piped()).spawn()?;
    drop(cmd);
    let pid = child.id() as i32;
    let mut group = None;
    let result = (|| -> Result<Option<i32>> {
        marker(&slot.file("pgid"), &pid.to_string())?;
        let cancel = slot.cancel_path(&slot.id);
        if stop.load(Ordering::Relaxed)
            || cancel.try_exists()?
            || lease.map(|l| l.ended()).transpose()?.unwrap_or(false)
        {
            return Ok(Some(130));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(Some(124));
        }
        group = crate::cgroup::Group::attach(child.id(), &slot.file("cgroup"))?;
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(b"go\n")?;
        let detached = terminal.is_some();
        if let Some(pty) = terminal {
            pty.ready(slot)?;
        }
        let mut release = offer.then_some(pipe);
        let expires = Instant::now() + Duration::from_secs(65);
        let mut stopped = None;
        let mut lost = None;
        let mut control = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        loop {
            match exited(pid) {
                Ok(true) => break,
                Ok(false) => (),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
            // After the single request frame the client holds stdin open.
            // Only an abandoned slot may be reclaimed by another caller.
            // SAFETY: one valid descriptor for the duration of poll.
            if !detached && lost.is_none() && unsafe { libc::poll(&mut control, 1, 0) } > 0 {
                if let Some(mut pipe) = release.take() {
                    let mut byte = [0];
                    if io::stdin().read_exact(&mut byte).is_ok()
                        && byte[0] == b'!'
                        && stopped.is_none()
                        && !stop.load(Ordering::Relaxed)
                        && !cancel.try_exists()?
                        && Instant::now() < expires
                    {
                        pipe.write_all(b"launch\n")?;
                        continue;
                    }
                    return Ok(Some(125));
                }
                marker(&slot.file("disconnected"), &slot.id)?;
                lost = Some(Instant::now() + Duration::from_secs(10));
            }
            if let Some((_, until)) = stopped {
                if Instant::now() >= until {
                    break;
                }
            } else {
                let reason = if stop.load(Ordering::Relaxed)
                    || cancel.try_exists()?
                    || lease.map(|l| l.ended()).transpose()?.unwrap_or(false)
                    || (release.is_some() && Instant::now() >= expires)
                    || lost.is_some_and(|until| Instant::now() >= until)
                {
                    Some(130)
                } else if deadline.is_some_and(|d| Instant::now() >= d) {
                    Some(124)
                } else {
                    None
                };
                if let Some(code) = reason {
                    // SAFETY: pid is the process group leader we have not reaped.
                    unsafe {
                        libc::killpg(pid, libc::SIGTERM);
                    }
                    stopped = Some((code, Instant::now() + Duration::from_secs(2)));
                }
            }
            sleep(WAIT);
        }
        Ok(stopped.map(|(code, _)| code))
    })();
    // SAFETY: we still own the unreaped child, including on startup errors.
    unsafe {
        libc::killpg(pid, libc::SIGKILL);
    }
    let status = child.wait()?;
    let until = Instant::now() + Duration::from_secs(2);
    while !gone(pid) {
        ensure!(Instant::now() < until, "couldn't confirm the command group ended");
        sleep(WAIT);
    }
    use std::os::unix::process::ExitStatusExt;
    let code = match &result {
        Ok(reason) => reason.unwrap_or_else(|| status.code().unwrap_or(128 + status.signal().unwrap_or(0))),
        Err(_) => 125,
    };
    let mut receipt = process_group::receipt(&slot.id, &slot.workspace, code)?;
    if let Some(group) = group {
        group.finish(&mut receipt)?;
    }
    result?;
    marker(&slot.file("usage"), &receipt.to_string())?;
    Ok(code)
}
