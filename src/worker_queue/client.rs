use super::{Challenge, Request, SignedTicket, Status, worker};
use crate::{
    config::{Config, Target},
    kind::ssh::Remote,
    lease, proc,
    state::{self, State, Ticket},
    time,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::PathBuf,
    process::{Child, Stdio},
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
struct Report {
    destination: String,
    turn: String,
    status: Status,
}

fn path(state: &State, id: &str, name: &str) -> PathBuf {
    state.run_dir(id).join(format!("queue-{name}.json"))
}

pub(crate) fn status(state: &State, ticket: &Ticket, name: &str, t: &Target) -> Result<Option<Status>> {
    let bytes = match fs::read(path(state, &ticket.id, name)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let report: Report = serde_json::from_slice(&bytes)?;
    ensure!(report.destination == state::ssh::destination(t)?, "worker queue destination changed");
    Ok(Some(report.status))
}

pub(crate) fn turn(state: &State, id: &str, name: &str, t: &Target, slot: u32) -> Result<Option<String>> {
    if !t.worker_queue {
        return Ok(None);
    }
    let id = id.strip_prefix("l-").unwrap_or(id);
    let report: Report = serde_json::from_slice(&fs::read(path(state, id, name))?)?;
    ensure!(
        report.destination == state::ssh::destination(t)? && report.status == (Status::Ready { slot }),
        "worker queue grant changed"
    );
    Ok(Some(report.turn))
}

pub(crate) struct Connection {
    child: Child,
    turn: String,
    buf: Vec<u8>,
    last: Instant,
    pulse: Instant,
    status: Option<Status>,
}

impl Connection {
    fn start(state: &State, ticket: &Ticket, name: &str, t: &Target, peak: Option<u64>) -> Result<Self> {
        let mut remote = Remote::new(t, state)?;
        let deadline = Instant::now() + Duration::from_secs(20);
        remote.prepare(t, None, Some(deadline))?;
        crate::identity::peer::ssh::sync(&remote, state, name, t, Some(deadline))?;
        let mut request = Request {
            version: 1,
            turn: format!("{}{}", time::nonce(), time::nonce()),
            id: if lease::is_id(&ticket.key) { ticket.key.clone() } else { ticket.id.clone() },
            workspace: ticket.workspace.clone(),
            agent: ticket.demand.agent.is_some() || ticket.demand.principal.is_some(),
            slots: t.capacity(),
            runtime: super::Runtime::worker(t),
            vm_image: t.image.clone().filter(|_| t.worker_vm()),
            class: ticket.demand.class,
            needs: ticket.demand.needs,
            peak,
            cache_key: ticket.demand.cache_keys.get(name).cloned(),
        };
        let mode = if t.worker_device.is_some() { "queue-signed" } else { "queue" };
        let child = remote
            .helper_command(&[mode, &remote.work_dir])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut conn =
            Self { child, turn: String::new(), buf: vec![], last: Instant::now(), pulse: Instant::now(), status: None };
        let fd = conn.child.stdout.as_ref().context("missing worker output")?.as_raw_fd();
        // SAFETY: the child output descriptor is live and owned by this connection.
        ensure!(unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == 0, "cannot configure worker pipe");
        let mut data = if let Some(device) = &t.worker_device {
            request.turn = conn.challenge(deadline)?;
            let (signer, signature) =
                worker::sign(state, device, name, remote.work_dir.as_ref(), &("queue", &request))?;
            conn.turn = request.turn.clone();
            serde_json::to_vec(&SignedTicket { request, signer, signature })?
        } else {
            conn.turn = request.turn.clone();
            serde_json::to_vec(&request)?
        };
        data.push(b'\n');
        ensure!(data.len() <= 4096, "worker ticket too large");
        proc::feed(&mut conn.child, &data, Some(deadline))?;
        Ok(conn)
    }

    fn challenge(&mut self, deadline: Instant) -> Result<String> {
        let stream = self.child.stdout.as_mut().context("missing worker output")?;
        let mut buf = [0u8; 128];
        let mut n = 0;
        while Instant::now() < deadline {
            match stream.read(&mut buf[n..]) {
                Ok(0) => bail!("signed queue unavailable, check xtd and queue.toml"),
                Ok(len) => {
                    n += len;
                    if buf[n - 1] == b'\n' {
                        let c: Challenge = serde_json::from_slice(&buf[..n])?;
                        ensure!(super::host::valid_turn(&c.turn), "invalid worker challenge");
                        return Ok(c.turn);
                    }
                    ensure!(n < buf.len(), "worker challenge too long");
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("worker challenge timed out")
    }

    fn read(&mut self, slots: u32) -> Result<Option<Status>> {
        let stream = self.child.stdout.as_mut().context("missing worker output")?;
        let mut buf = [0u8; 1024];
        for _ in 0..16 {
            match stream.read(&mut buf) {
                Ok(0) => {
                    if matches!(self.status, Some(Status::Refused { .. })) {
                        break;
                    }
                    bail!("worker queue closed, check xtd and queue.toml");
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&buf[..n]);
                    while let Some(end) = self.buf.iter().position(|b| *b == b'\n') {
                        let msg: Status = serde_json::from_slice(&self.buf[..end])?;
                        self.buf.drain(..=end);
                        if let Status::Ready { slot } = msg {
                            ensure!((1..=slots).contains(&slot), "invalid worker slot");
                        }
                        self.status = Some(msg);
                        self.last = Instant::now();
                    }
                    ensure!(self.buf.len() <= 4096, "worker reply too large");
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(self.last.elapsed() < Duration::from_secs(20), "worker queue stopped responding");
        if self.pulse.elapsed() >= Duration::from_secs(3) && !matches!(self.status, Some(Status::Refused { .. })) {
            proc::feed(&mut self.child, b".", Some(Instant::now() + Duration::from_secs(1)))?;
            self.pulse = Instant::now();
        }
        Ok(self.status.clone())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        // Give a healthy handler time to remove its own entry on EOF.
        // A killed handler is also reaped by the next book transaction.
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            if !matches!(proc::reap_group(&mut self.child), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        proc::terminate(&mut self.child);
    }
}

#[derive(Default)]
pub(crate) struct Line {
    connected: BTreeMap<String, Connection>,
    reports: BTreeMap<String, Report>,
}

impl Line {
    // Called by the waiting process, never the scheduler or under queue.lock.
    pub fn update(
        &mut self,
        state: &State,
        cfg: &Config,
        ticket: &Ticket,
        wanted: &BTreeMap<String, Option<u64>>,
    ) -> Result<bool> {
        let mut changed = false;
        let remove = self.connected.keys().filter(|name| !wanted.contains_key(*name)).cloned().collect::<BTreeSet<_>>();
        for name in remove {
            self.connected.remove(&name);
            if self.reports.get(&name).is_some_and(|r| matches!(r.status, Status::Refused { .. })) {
                continue;
            }
            if self.reports.remove(&name).is_some() {
                fs::remove_file(path(state, &ticket.id, &name))?;
            }
            changed = true;
        }
        for (name, peak) in wanted {
            let t = cfg.target(name)?;
            ensure!(t.worker_queue, "target no longer queues on worker");
            let result = (|| -> Result<(String, Option<Status>)> {
                if !self.connected.contains_key(name) {
                    self.connected.insert(name.clone(), Connection::start(state, ticket, name, t, *peak)?);
                }
                let conn = self.connected.get_mut(name).unwrap();
                Ok((conn.turn.clone(), conn.read(t.capacity())?))
            })();
            let (turn, status) = match result {
                Ok((turn, Some(status))) => (turn, status),
                Ok((_, None)) => continue,
                Err(e) => (String::new(), Status::Refused { reason: format!("worker queue unavailable: {e:#}") }),
            };
            if self.reports.get(name).is_none_or(|r| r.status != status || r.turn != turn) {
                let report = Report { destination: state::ssh::destination(t)?, turn, status };
                state::write_atomic(&path(state, &ticket.id, name), &serde_json::to_vec(&report)?)?;
                self.reports.insert(name.clone(), report);
                changed = true;
            }
        }
        Ok(changed)
    }

    pub fn take(&mut self, name: &str, slot: u32) -> Result<Connection> {
        let conn = self.connected.remove(name).context("lost queue connection")?;
        ensure!(conn.status == Some(Status::Ready { slot }), "worker queue changed");
        Ok(conn)
    }
}
