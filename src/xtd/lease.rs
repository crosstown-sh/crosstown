//! Reservations on this machine, shared by unrelated SSH connections.
//! Keeper and current command each take a shared slot lock. An ordinary
//! run needs the exclusive lock, even if the other endpoint is older.
//! The serial lock protects the grant and admits only one command at once.
use super::{Slot, WAIT, lock, marker};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::OpenOptionsExt, process::CommandExt},
    },
    process::{Command, Stdio},
    thread::sleep,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros().try_into()?)
}

fn open(slot: &Slot, name: &str) -> Result<File> {
    Ok(OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(slot.file(name))?)
}

fn shared(slot: &Slot) -> Result<File> {
    shared_file(slot.open_lock()?)
}

fn shared_file(file: File) -> Result<File> {
    // SAFETY: this file owns the descriptor for the duration of flock.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error()).context("worker slot occupied");
    }
    Ok(file)
}

fn serial(slot: &Slot) -> Result<File> {
    let file = open(slot, "serial")?;
    let end = Instant::now() + Duration::from_secs(2);
    while !lock(&file)? {
        ensure!(Instant::now() < end, "leased slot busy");
        sleep(WAIT);
    }
    Ok(file)
}

#[derive(Serialize, Deserialize)]
struct Grant {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<crosstown::worker_queue::Binding>,
    id: String,
    workspace: String,
    expires: u64,
    idle: u64,
    ready: u64,
}

impl Grant {
    fn read(slot: &Slot) -> Result<Option<Self>> {
        match fs::read(slot.file("lease")) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn save(&self, slot: &Slot) -> Result<()> {
        marker(&slot.file("lease"), &serde_json::to_string(self)?)
    }
    fn remaining(&self) -> Result<u64> {
        let now = now()?;
        Ok(self.expires.min(self.ready.saturating_add(self.idle)).saturating_sub(now))
    }
}

fn retired(slot: &Slot, id: &str) -> std::path::PathBuf {
    slot.dir().join(format!("released-{id}"))
}

pub fn reserve(slot: &Slot, ttl: &str, idle: &str, turn: Option<&str>, signature: Option<&str>) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args([super::PROTOCOL, "keep"])
        .arg(&slot.work)
        .arg(&slot.workspace)
        .arg(slot.number.to_string())
        .args([&slot.id, ttl, idle])
        .args(turn)
        .args(signature)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe. Detach the holder from sshd.
    unsafe {
        cmd.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut child = cmd.spawn()?;
    let mut ack = String::new();
    io::BufReader::new(child.stdout.take().context("missing grant pipe")?).read_line(&mut ack)?;
    if ack.trim() != format!("held {}", slot.id) {
        let _ = child.try_wait();
        bail!("slot {} could not be reserved", slot.number);
    }
    print!("{ack}");
    Ok(())
}

// The original grant stream is the only authority that can renew this
// reservation. Poll even while a command owns serial. A late byte cannot
// revive a timed-out stream, and EOF retires it immediately.
fn heartbeat(last: &mut Instant) -> bool {
    if last.elapsed() >= crosstown::worker_queue::HEARTBEAT_TIMEOUT {
        return false;
    }
    let mut input = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    // SAFETY: one stack pollfd for our control pipe.
    match unsafe { libc::poll(&mut input, 1, 0) } {
        0 => true,
        -1 => io::Error::last_os_error().kind() == io::ErrorKind::Interrupted,
        _ => {
            let mut byte = [0];
            if input.revents != libc::POLLIN || io::stdin().read_exact(&mut byte).is_err() || byte != [1] {
                return false;
            }
            // A peer that stops reading replies must never block expiry.
            let mut reply = libc::pollfd { fd: 1, events: libc::POLLOUT, revents: 0 };
            // SAFETY: one stack pollfd for the exclusive reply pipe.
            if unsafe { libc::poll(&mut reply, 1, 0) } != 1 || reply.revents != libc::POLLOUT {
                return false;
            }
            *last = Instant::now();
            let mut output = io::stdout().lock();
            output.write_all(&byte).and_then(|_| output.flush()).is_ok()
        }
    }
}

pub fn keep(
    slot: &Slot,
    ttl: u64,
    idle: u64,
    turn: Option<&str>,
    signature: Option<&str>,
    foreground: bool,
) -> Result<()> {
    ensure!(ttl > 0 && idle > 0, "invalid lease lifetime");
    let serial = serial(slot)?;
    ensure!(lock(&open(slot, "editor")?)?, "slot in use by SSH");
    let owner = open(slot, "holder")?;
    ensure!(lock(&owner)?, "slot already reserved");
    let _slot = shared(slot)?;
    slot.verify_idle()?;
    let launch = crosstown::worker_queue::Launch::reserve(
        &slot.workspace,
        slot.number,
        &slot.id,
        (ttl, idle),
        foreground,
        turn,
        signature,
    );
    let active = crosstown::worker_queue::claim(&slot.work, &launch, turn)?;
    let closed = retired(slot, &slot.id);
    ensure!(!closed.try_exists()?, "lease released");
    let start = now()?;
    let hard = Instant::now().checked_add(Duration::from_micros(ttl)).context("invalid TTL")?;
    let grant = Grant {
        binding: active.as_ref().and_then(|a| a.binding.clone()),
        id: slot.id.clone(),
        workspace: slot.workspace.clone(),
        expires: start.checked_add(ttl).context("invalid TTL")?,
        idle,
        ready: start,
    };
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(slot.dir().join(format!("granted-{}", slot.id)))?;
    grant.save(slot)?;
    marker(&slot.file("lease-tree"), "")?;
    marker(&slot.file("workspace"), &slot.workspace)?;
    marker(&slot.file("cache"), "")?;
    writeln!(io::stdout(), "held {}", slot.id)?;
    drop(serial);
    let guard = open(slot, "serial")?;
    let mut last = Instant::now();
    loop {
        sleep(Duration::from_millis(100));
        if !slot.dir().is_dir() {
            return Ok(());
        }
        let released = closed.try_exists()?;
        let hard_stop = released || Instant::now() >= hard || (foreground && !heartbeat(&mut last));
        if hard_stop && !released {
            marker(&closed, &slot.id)?;
        }
        if !lock(&guard)? {
            continue;
        }
        let current = Grant::read(slot)?.context("lost lease")?;
        ensure!(current.id == slot.id, "lease changed");
        if hard_stop || current.remaining()? == 0 {
            marker(&closed, &slot.id)?;
            slot.verify_idle()?;
            fs::remove_file(slot.file("lease"))?;
            return Ok(());
        }
        // SAFETY: guard owns the serial lock and stays open across polls.
        if unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_UN) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
}

// Retire the specific ID even if the grant request has yet to arrive.
pub fn release(slot: &Slot) -> Result<()> {
    let closed = retired(slot, &slot.id);
    marker(&closed, &slot.id)?;
    let end = Instant::now() + Duration::from_secs(12);
    let serial = open(slot, "serial")?;
    let holder = open(slot, "holder")?;
    loop {
        if lock(&serial)? {
            if Grant::read(slot)?.is_none_or(|g| g.id != slot.id) {
                break;
            }
            if lock(&holder)? {
                // The holder disappeared without clearing its grant.
                let _guard = shared(slot)?;
                slot.verify_idle()?;
                fs::remove_file(slot.file("lease"))?;
                break;
            }
            // SAFETY: serial is an owned descriptor locked above.
            if unsafe { libc::flock(serial.as_raw_fd(), libc::LOCK_UN) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
        ensure!(Instant::now() < end, "lease cleanup pending");
        sleep(WAIT);
    }
    println!("released {}", slot.id);
    Ok(())
}

// Keep the checkout pinned through disconnect and process cleanup. A
// live terminal can share its checkout, but a sync cannot replace it.
pub(super) struct Editor {
    slot: Slot,
    id: String,
    terminal: bool,
    temporary: bool,
    _slot: File,
    _editor: File,
}

impl Drop for Editor {
    fn drop(&mut self) {
        if self.temporary {
            // Retire the exact ID even if the client was killed before
            // it could send a separate release. The keeper owns cleanup.
            let _ = marker(&retired(&self.slot, &self.id), &self.id);
        }
    }
}

impl Editor {
    pub fn enter(work: &std::path::Path, id: &str, temporary: bool) -> Result<(Self, std::path::PathBuf)> {
        ensure!(work.is_absolute() && crosstown::is_lease_id(id), "invalid editor address");
        let access = crosstown::worker_queue::SessionAccess::editor(work)?;
        for number in 1..=access.slots {
            let mut slot = Slot { work: work.into(), number, id: String::new(), workspace: String::new() };
            let Some(grant) = Grant::read(&slot)? else { continue };
            if grant.id != id {
                continue;
            }
            let guard = shared(&slot)?;
            let editor = shared_file(open(&slot, "editor")?)?;
            slot.workspace = grant.workspace;
            slot.id = slot.current()?.unwrap_or_default();
            let terminal = !slot.id.is_empty() && super::terminal::allows(&slot, &access, id)?;
            // The serial lock also protects the keeper's periodic check.
            let _serial = if terminal { None } else { Some(serial(&slot)?) };
            let mut this = Self { slot, id: id.into(), terminal, temporary: false, _slot: guard, _editor: editor };
            this.check()?;
            let slot = &this.slot;
            let tree = fs::read_to_string(slot.file("lease-tree"))?;
            if temporary {
                ensure!(
                    !terminal && slot.workspace == "editor" && tree.is_empty(),
                    "expected temporary SSH reservation"
                );
                this.temporary = true;
            }
            let cwd = if tree.starts_with(&format!("{id} ")) {
                slot.work
                    .join(&slot.workspace)
                    .join(format!("s{}", slot.number))
                    .join(if tree == format!("{id} none") { "machine" } else { "src" })
            } else {
                ensure!(!terminal && tree.is_empty(), "checkout unavailable");
                std::path::PathBuf::from(std::env::var_os("HOME").context("missing worker home")?)
            };
            ensure!(cwd.is_absolute() && cwd.is_dir(), "missing working directory");
            return Ok((this, cwd));
        }
        bail!("SSH lease unavailable")
    }
    pub fn check(&self) -> Result<()> {
        let slot = &self.slot;
        let access = crosstown::worker_queue::SessionAccess::editor(&slot.work)?;
        let g = Grant::read(slot)?.context("SSH lease ended")?;
        ensure!(
            slot.number <= access.slots
                && g.id == self.id
                && g.workspace == slot.workspace
                && !retired(slot, &self.id).try_exists()?
                && !lock(&open(slot, "holder")?)?
                && g.expires > now()?,
            "SSH lease expired"
        );
        let owner = g.binding.as_ref().context("unsigned lease")?;
        if self.terminal {
            ensure!(super::terminal::allows(slot, &access, &self.id)?, "terminal unavailable");
        } else {
            ensure!(g.remaining()? > 0, "idle lease expired");
            access.check(owner, &[])?;
        }
        Ok(())
    }
}

pub struct CommandGuard<'a> {
    slot: &'a Slot,
    grant: Grant,
    _serial: File,
    _slot: File,
}
impl<'a> CommandGuard<'a> {
    pub fn take(slot: &'a Slot, id: &str) -> Result<Self> {
        let serial = serial(slot)?;
        ensure!(lock(&open(slot, "editor")?)?, "lease in use by SSH");
        let shared = shared(slot)?;
        let grant = Grant::read(slot)?.context("missing lease")?;
        ensure!(grant.id == id && grant.workspace == slot.workspace, "wrong reservation");
        ensure!(
            !lock(&open(slot, "holder")?)? && !retired(slot, id).try_exists()? && grant.remaining()? > 0,
            "lease expired"
        );
        slot.verify_idle()?;
        Ok(Self { slot, grant, _serial: serial, _slot: shared })
    }

    pub fn binding(&self) -> Option<&crosstown::worker_queue::Binding> {
        self.grant.binding.as_ref()
    }

    pub fn deadline(&self) -> Result<Instant> {
        let us = self.grant.expires.checked_sub(now()?).context("lease expired")?;
        Instant::now().checked_add(Duration::from_micros(us)).context("invalid TTL")
    }

    pub fn ended(&self) -> Result<bool> {
        Ok(retired(self.slot, &self.grant.id).try_exists()? || lock(&open(self.slot, "holder")?)?)
    }

    pub fn finish(&mut self, end_session: bool) -> Result<()> {
        if end_session {
            marker(&retired(self.slot, &self.grant.id), &self.grant.id)?;
        }
        self.grant.ready = now()?;
        self.grant.save(self.slot)
    }
}

pub fn cancelled(slot: &Slot) -> Result<bool> {
    if !fs::read_to_string(slot.file("leased-run")).is_ok_and(|s| s == slot.id) {
        return Ok(false);
    }
    let serial = open(slot, "serial")?;
    if !lock(&serial)? {
        return Ok(false);
    }
    if slot.current()?.as_ref() == Some(&slot.id) {
        let _guard = shared(slot)?;
        slot.verify_idle()?;
    }
    Ok(true)
}
