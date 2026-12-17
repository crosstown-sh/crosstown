//! A live lease owns one local lock and, for a worker, one grant stream.
//! No renewal updates the idle clock or changes the absolute expiry.
use super::{Lease, Phase};
use crate::{
    config::Target,
    kind::ssh::Remote,
    proc,
    state::{Lock, State},
    worker_queue::HEARTBEAT_TIMEOUT,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::{self, Read},
    os::unix::process::CommandExt,
    process::{Child, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

pub(super) fn gone(state: &State, id: &str) -> Result<bool> {
    let run = &id[2..];
    if state.owner_gone(run)? {
        return Ok(true);
    }
    let stamp = fs::metadata(state.run_dir(run).join("owner"))?.modified()?;
    Ok(stamp.elapsed().unwrap_or_default() >= HEARTBEAT_TIMEOUT)
}

// An exec may belong to a different process from the foreground holder.
// Observe both owners independently, even if neither client can run cleanup.
pub(crate) struct Monitor<'a> {
    state: &'a State,
    id: &'a str,
}

impl<'a> Monitor<'a> {
    pub(crate) fn new(state: &'a State, lease: Option<&'a str>) -> Result<Option<Self>> {
        let Some(id) = lease else { return Ok(None) };
        let l = Lease::read(state, id)?;
        if !l.foreground() {
            return Ok(None);
        }
        ensure!(l.state == Phase::Busy && !gone(state, id)?, "lease holder lost before launch");
        Ok(Some(Self { state, id }))
    }

    pub(crate) fn lost(&self) -> bool {
        gone(self.state, self.id).unwrap_or(true)
    }
}

struct Stream(Child);

impl Stream {
    fn confirm(&mut self, expected: &[u8], end: Instant) -> Result<()> {
        let stdout = self.0.stdout.as_mut().context("no reservation stream")?;
        let mut data = vec![0; expected.len()];
        let mut rest = data.as_mut_slice();
        while !rest.is_empty() {
            proc::check(Some(end))?;
            match stdout.read(rest) {
                Ok(0) => bail!("lease stream closed"),
                Ok(n) => rest = &mut rest[n..],
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => {
                    thread::sleep(Duration::from_millis(40))
                }
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(data == expected, "invalid lease confirmation");
        Ok(())
    }

    fn reserve(target: &Target, state: &State, lease: &Lease) -> Result<Self> {
        let mut stream = Self(
            Remote::reservation_command(target, state, lease, false)?
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()?,
        );
        proc::pipe(stream.0.stdout.as_ref().context("missing lease confirmation pipe")?, libc::POLLIN)?;
        stream
            .confirm(format!("held {}\n", lease.id).as_bytes(), Instant::now() + Duration::from_secs(20))
            .with_context(|| format!("no foreground lease confirmation from {}", lease.target))?;
        Ok(stream)
    }

    fn renew(&mut self, deadline: Instant) -> Result<()> {
        proc::feed(&mut self.0, &[1], Some(deadline))?;
        self.confirm(&[1], deadline)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            if !matches!(proc::reap_group(&mut self.0), Ok(None)) {
                return;
            }
            thread::sleep(Duration::from_millis(40));
        }
        proc::terminate(&mut self.0);
    }
}

pub(super) struct Holder {
    stop: mpsc::Sender<()>,
    task: Option<thread::JoinHandle<()>>,
}

impl Holder {
    pub(super) fn start(target: &Target, state: &State, lease: &Lease, owner: Lock) -> Result<Self> {
        let mut stream = lease.ssh.as_ref().map(|_| Stream::reserve(target, state, lease)).transpose()?;
        let (stop, rx) = mpsc::channel();
        owner.touch()?;
        let mut last = Instant::now();
        let task = thread::Builder::new().name("lease-heartbeat".into()).spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_secs(2)) {
                let end = last + HEARTBEAT_TIMEOUT;
                if Instant::now() >= end
                    || stream.as_mut().is_some_and(|s| s.renew(end).is_err())
                    || Instant::now() >= end
                    || owner.touch().is_err()
                {
                    break;
                }
                last = Instant::now();
            }
            drop(owner);
        })?;
        Ok(Self { stop, task: Some(task) })
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}
