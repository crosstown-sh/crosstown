//! A foreground boot service, supervised by the image's service manager.
//! Only local configuration selects the stop program. Socket clients can
//! supply a fixed-size signed renewal and nothing else.
#[cfg(test)]
mod tests;

use super::{Binding, FRAME};
use crate::{identity, proc, time};
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::Signature;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    binding: Binding,
    stop: Vec<String>,
    booted_at: Option<u64>,
    budget_until: Option<u64>,
    startup_secs: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Lease,
    Uptime,
    Budget,
    Clock,
    State,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    binding: Binding,
    last: Option<u64>,
    lease_until: u64,
    budget_until: u64,
    uptime_until: u64,
    checked_at: u64,
    stopping: Option<Reason>,
    confirmed: bool,
}

impl Journal {
    fn uptime_bound(config: &Config) -> u64 {
        let p = &config.binding.watchdog;
        let boot = config.booted_at.unwrap_or(p.started).min(p.started);
        boot.saturating_add(p.uptime_until.saturating_sub(p.started))
    }

    fn new(config: &Config) -> Self {
        let p = &config.binding.watchdog;
        Self {
            binding: config.binding.clone(),
            last: None,
            lease_until: p.started.saturating_add(config.startup_secs.unwrap_or(180)),
            budget_until: p.expires_at.min(config.budget_until.unwrap_or(u64::MAX)),
            uptime_until: Self::uptime_bound(config),
            checked_at: p.started,
            stopping: None,
            confirmed: false,
        }
    }

    fn expire(&mut self, now: u64) -> Option<Reason> {
        let p = &self.binding.watchdog;
        if self.stopping.is_none() {
            self.stopping = if now < self.checked_at {
                Some(Reason::Clock)
            } else if now >= self.budget_until || now >= p.expires_at {
                Some(Reason::Budget)
            } else if now >= self.uptime_until {
                Some(Reason::Uptime)
            } else if now >= self.lease_until {
                Some(Reason::Lease)
            } else {
                None
            };
        }
        self.checked_at = now;
        self.stopping
    }

    fn renew(&mut self, frame: &[u8; FRAME], now: u64) -> Result<u64> {
        ensure!(self.expire(now).is_none(), "lease ended");
        let issued = u64::from_be_bytes(frame[..8].try_into()?);
        let p = &self.binding.watchdog;
        let until = issued.checked_add(p.ttl).context("invalid renewal")?;
        ensure!(issued >= p.started && issued <= now && until > now, "heartbeat outside its time window");
        ensure!(self.last.is_none_or(|last| issued > last), "stale heartbeat");
        identity::verifying_key(&p.public_key)?
            .verify_strict(&self.binding.payload(issued)?, &Signature::from_bytes(frame[8..].try_into()?))
            .map_err(|_| anyhow::anyhow!("invalid heartbeat signature"))?;
        self.last = Some(issued);
        self.lease_until = until;
        Ok(issued)
    }

    fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().context("missing state directory")?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(tmp.as_file_mut(), self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }
}

fn stop(config: &Config, reason: Reason) -> Result<()> {
    let b = &config.binding;
    let mut request = serde_json::to_vec(&json!({
        "version": 1, "operation": "stop", "account": b.account, "name": b.name,
        "id": b.id, "lease": b.lease, "reason": reason
    }))?;
    request.push(b'\n');
    let out = proc::output_limited(
        Command::new(&config.stop[0])
            .args(&config.stop[1..])
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("LC_ALL", "C")
            .current_dir("/"),
        Some(&request),
        Some(Instant::now() + Duration::from_secs(10)),
        false,
        65536,
    )?;
    ensure!(out.status.success(), "watchdog stop failed");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).context("invalid watchdog response")?;
    ensure!(
        v["version"] == 1
            && v["operation"] == "stop"
            && v["account"] == b.account
            && v["name"] == b.name
            && v["lease"] == b.lease
            && v["id"] == b.id
            && v["ok"] == true,
        "unconfirmed watchdog stop"
    );
    Ok(())
}

fn bind(path: &Path) -> Result<UnixListener> {
    // The process holds the directory's exclusive lock. Never unlink
    // anything other than a stale socket owned by this service.
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(m.file_type().is_socket() && m.uid() == unsafe { libc::geteuid() }, "occupied watchdog path");
            fs::remove_file(path)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn receive(stream: &mut UnixStream) -> Result<[u8; FRAME]> {
    // Limit the whole frame, including a peer that drips one byte at a time.
    let end = Instant::now() + Duration::from_millis(200);
    let mut frame = [0; FRAME];
    let mut pos = 0;
    while pos < frame.len() {
        let left = end.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), "heartbeat timed out");
        stream.set_read_timeout(Some(left))?;
        let n = stream.read(&mut frame[pos..])?;
        ensure!(n != 0, "short heartbeat");
        pos += n;
    }
    Ok(frame)
}

pub(crate) fn serve(file: &str) -> Result<i32> {
    // The image supplies a private file, never a job or a socket peer.
    ensure!(Path::new(file).is_absolute(), "absolute watchdog configuration required");
    let input = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file)?;
    let info = input.metadata()?;
    ensure!(
        info.is_file()
            && info.len() <= 65536
            && info.mode() & 0o022 == 0
            && (info.uid() == 0 || info.uid() == unsafe { libc::geteuid() }),
        "unsafe watchdog configuration"
    );
    let cfg: Config = serde_json::from_reader(input.take(65537))?;
    let binding = &cfg.binding;
    let p = &binding.watchdog;
    ensure!(
        p.version == 1
            && (6..=600).contains(&p.ttl)
            && p.expires_at > p.started
            && p.uptime_until > p.started
            && (1..=180).contains(&cfg.startup_secs.unwrap_or(180)),
        "invalid watchdog policy"
    );
    ensure!(
        super::super::machine_name(&binding.name)
            && [&binding.id, &binding.account, &binding.lease].iter().all(|s| super::super::identifier(s)),
        "invalid machine binding"
    );
    identity::verifying_key(&p.public_key)?;
    super::super::io::program(&cfg.stop)?;
    let socket = Path::new(&p.socket);
    ensure!(socket.is_absolute(), "watchdog socket must be absolute");
    let dir = socket.parent().context("missing watchdog directory")?;
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
        "unsafe watchdog directory"
    );
    let state = dir.join("watchdog-state.json");
    let budget = dir.join("budget-until");
    let lock_path = dir.join("watchdog.lock");
    ensure!(socket != state && socket != budget && socket != lock_path, "reserved watchdog path");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lock_path)?;
    lock.try_lock().context("watchdog already running")?;
    let mut journal = match fs::read(&state) {
        Ok(data) => serde_json::from_slice::<Journal>(&data)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Journal::new(&cfg),
        Err(e) => return Err(e.into()),
    };
    ensure!(journal.binding == *binding, "watchdog belongs to another machine or lease");
    if journal.confirmed {
        return Ok(0);
    }
    journal.budget_until = journal.budget_until.min(cfg.budget_until.unwrap_or(u64::MAX));
    journal.uptime_until = journal.uptime_until.min(Journal::uptime_bound(&cfg));
    let reason = match monitor(&mut journal, &state, &budget, socket) {
        Ok(reason) => reason,
        Err(error) => {
            // A full volume must never buy more runtime. The verified
            // binding is still in memory. Do not acknowledge a renewal.
            eprintln!("xtd: watchdog could not maintain state: {error}");
            *journal.stopping.get_or_insert(Reason::State)
        }
    };
    if let Err(error) = journal.save(&state) {
        eprintln!("xtd: stop intent could not be saved: {error}");
    }
    // A restart resumes this exact idempotent stop. Nothing can restore
    // a lease that reached its terminal deadline.
    let mut delay = 1;
    loop {
        if stop(&cfg, reason).is_ok() {
            journal.confirmed = true;
            journal.save(&state)?;
            return Ok(0);
        }
        eprintln!("xtd: watchdog stop unconfirmed, retrying in {delay}s");
        thread::sleep(Duration::from_secs(delay));
        delay = (delay * 2).min(30);
    }
}

fn monitor(journal: &mut Journal, state: &Path, budget: &Path, socket: &Path) -> Result<Reason> {
    let start = Instant::now();
    let wall = time::now_s();
    let now = || wall.saturating_add(start.elapsed().as_secs()).max(time::now_s());
    journal.save(state)?;
    let mut listener = None;
    loop {
        let limit = match fs::read_to_string(budget) {
            Ok(text) => text.trim().parse::<u64>().unwrap_or(0),
            Err(e) if e.kind() == io::ErrorKind::NotFound => u64::MAX,
            Err(_) => 0,
        };
        if limit < journal.budget_until {
            journal.budget_until = limit;
            journal.save(state)?;
        }
        if let Some(reason) = journal.expire(now()) {
            return Ok(reason);
        }
        if listener.is_none() {
            listener = Some(bind(socket)?);
        }
        match listener.as_ref().unwrap().accept() {
            Ok((mut peer, _)) => {
                if let Ok(frame) = receive(&mut peer)
                    && let Ok(issued) = journal.renew(&frame, now())
                {
                    journal.save(state)?;
                    if peer.set_write_timeout(Some(Duration::from_millis(100))).is_ok() {
                        let _ = peer.write_all(&issued.to_be_bytes());
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(100)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) => return Err(e.into()),
        }
    }
}

pub(crate) fn forward(socket: &str) -> Result<i32> {
    ensure!(Path::new(socket).is_absolute(), "invalid watchdog socket");
    let mut frame = [0; FRAME];
    io::stdin().read_exact(&mut frame)?;
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(&frame)?;
    let mut ack = [0; 8];
    stream.read_exact(&mut ack)?;
    if ack != frame[..8] {
        bail!("invalid heartbeat receipt");
    }
    io::stdout().write_all(&ack)?;
    Ok(0)
}
