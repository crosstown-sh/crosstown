//! What xt keeps on this machine: slot locks, the queue, runs and the ledger.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{config, time};

pub mod budget;
pub mod ci;
pub mod local;
pub mod request;
pub mod ssh;
pub(crate) mod traffic;

pub struct State {
    pub root: PathBuf,
}

/// An flock held for as long as this value lives.
pub struct Lock {
    file: File,
    // Keep the worker's place until the supervisor takes the actual slot.
    pub(crate) worker: Option<crate::worker_queue::Connection>,
}

impl Lock {
    pub(crate) fn touch(&self) -> io::Result<()> {
        self.file.set_modified(std::time::SystemTime::now())
    }

    /// A child that can outlive xt keeps this lock across exec. Change
    /// CLOEXEC only in that child, never on the parent's shared descriptor.
    pub fn inherit(self, command: &mut std::process::Command) {
        use std::os::unix::process::CommandExt;
        // SAFETY: the closure owns the descriptor. fcntl is async-signal-safe
        // and the closure does no allocation or locking after fork.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(self.file.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    pub fn write_note(&mut self, note: &str) -> io::Result<()> {
        self.file.rewind()?;
        self.file.set_len(0)?;
        self.file.write_all(note.as_bytes())
    }

    pub fn clear_note(&mut self) -> io::Result<()> {
        self.file.set_len(0)
    }

    /// What the last holder wrote (a crashed holder's note stays behind).
    pub fn note(&self) -> io::Result<String> {
        let mut f = &self.file;
        let mut s = String::new();
        f.rewind()?;
        f.read_to_string(&mut s)?;
        Ok(s)
    }
}

fn flock(file: &File, block: bool) -> io::Result<bool> {
    let op = libc::LOCK_EX | if block { 0 } else { libc::LOCK_NB };
    loop {
        // SAFETY: flock on a descriptor this File owns.
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EWOULDBLOCK) => return Ok(false),
            Some(libc::EINTR) => continue,
            _ => return Err(err),
        }
    }
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(path)
}

/// Write a file whole: a reader sees the old content or the new, never part.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    // A PID distinguishes clients, but concurrent shards can publish the
    // same wrapper script. Serialize the short write/rename within a client.
    static PUBLISH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = PUBLISH.lock().map_err(|_| io::Error::other("state writer interrupted"))?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let result = file.write_all(data).and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticket {
    /// A busy reading resets this to None. Store the first quiet sample's
    /// timestamp so another caller cannot count the same cached reading twice.
    #[serde(default)]
    pub recovering: std::collections::BTreeMap<String, Option<u64>>,
    #[serde(default)]
    pub refused: Vec<String>,
    #[serde(default)]
    pub demand: crate::admission::Demand,
    pub id: String,
    pub pid: u32,
    /// Its place in line (microseconds). A request that supersedes another takes its place.
    pub order_us: u64,
    pub eligible: Vec<String>,
    pub pay_after_us: Option<u64>,
    pub workspace: String,
    pub key: String,
    /// Its --timeout, which bounds what a run on someone else's runners can bill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// The on-disk names are also read by older xt processes sharing this queue.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    #[default]
    Queued,
    Running,
    Done,
    Cancelled,
    Timeout,
    Failed,
    Replaced,
    Refused,
    Unavailable,
    Preempted,
    /// The provider's job ended, but xt couldn't fetch its results.
    Unreachable,
}

impl RunState {
    /// Shared by the activity filter and log history. Cancellation, replacement,
    /// preemption and unreachable results can all carry a nonzero exit without
    /// a command failure.
    pub(crate) fn failed(self, exit: Option<i32>) -> bool {
        match self {
            Self::Done => exit.is_some_and(|code| code != 0),
            Self::Failed | Self::Timeout | Self::Unavailable | Self::Refused => true,
            Self::Queued | Self::Running | Self::Cancelled | Self::Replaced | Self::Preempted | Self::Unreachable => {
                false
            }
        }
    }

    fn permits(self, next: Self) -> bool {
        use RunState::*;
        matches!(
            (self, next),
            (Queued, Running | Replaced | Refused | Cancelled | Failed)
                | (Running, Done | Timeout | Cancelled | Failed | Unavailable | Preempted | Unreachable)
        )
    }
}

impl std::fmt::Display for RunState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use RunState::*;
        f.write_str(match self {
            Queued => "queued",
            Running => "running",
            Done => "done",
            Cancelled => "cancelled",
            Timeout => "timeout",
            Failed => "failed",
            Replaced => "replaced",
            Refused => "refused",
            Unavailable => "unavailable",
            Preempted => "preempted",
            Unreachable => "unreachable",
        })
    }
}

/// The per-invocation decision, independent of later configuration edits.
/// Requested does not guarantee that a file could be created or written.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShimCapture {
    Off,
    OptedOut,
    IncompatibleStreams,
    Requested,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct RunMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shim_capture: Option<ShimCapture>,
    /// A retry always has a separate ID, admission, log and final record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry_preempted: bool,
    /// Original execution for a caller admitted to a shared command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined_to: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warm_pool: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_parent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub toolchains: Vec<crate::software::managed::Offer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<crate::placement::startup::Observation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<budget::Account>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard: Option<crate::shard::Shard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<Execution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_us: Option<u64>,
    #[serde(default)]
    pub demand: crate::admission::Demand,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<crate::admission::Claim>,
    pub id: String,
    pub pid: u32,
    pub state: RunState,
    pub target: Option<String>,
    pub slot: Option<u32>,
    pub workspace: String,
    pub commit: Option<String>,
    pub dirty: bool,
    #[serde(default)]
    pub no_source: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<crate::snapshot::FileSummary>,
    pub cwd: String,
    pub dir: String,
    pub command: String,
    pub created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_us: Option<u64>,
    #[serde(default)]
    pub started_us: Option<u64>,
    pub started: Option<u64>,
    pub ended: Option<u64>,
    pub exit: Option<i32>,
    /// On a target that isn't your own: the longest its job can last (seconds), so
    /// the minutes it may still bill are held back from the target's included minutes
    /// while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci: Option<ci::Reservation>,
    /// The commit xt made of the tree it sent, so a run that starts with files this
    /// one kept (--input) runs on the same tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Execution {
    connector: String,
    runtime: String,
    transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discovered: Option<bool>,
}

impl Execution {
    pub fn for_target(target: &config::Target) -> Self {
        use crate::connector::Delivery;
        let transport = match target.connector().profile().delivery {
            Delivery::InPlace => "local",
            Delivery::Sandbox if target.kind == config::Kind::Vm => "virtio",
            Delivery::Sandbox => "unix",
            Delivery::Worker
                if target.fallbacks.is_some()
                    || (target.kind == config::Kind::Xtd && crate::identity::peer::direct::discovers(target)) =>
            {
                "unconfirmed"
            }
            Delivery::Worker if target.kind == config::Kind::Xtd => crate::identity::peer::direct::transport(target),
            Delivery::Worker => "ssh",
            Delivery::Job => "provider",
        };
        Self {
            connector: target.kind.name().into(),
            runtime: target.connector().capabilities(target).runtime.into(),
            transport: transport.into(),
            route_index: None,
            discovered: None,
        }
    }
}

impl RunMeta {
    pub(crate) fn container(&self) -> bool {
        self.execution.as_ref().is_some_and(|e| e.connector == "container" && e.runtime == "container")
    }
    pub fn is_live(&self) -> bool {
        matches!(self.state, RunState::Queued | RunState::Running)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEntry {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warm_pool: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_parent: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unpriced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<budget::Account>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<crate::identity::agent::Principal>,
    #[serde(default)]
    pub usd_micros: u64,
    pub run: String,
    pub target: String,
    pub provider: String,
    pub seconds: u64,
    /// What it used of its pool's allowance: for a provider, the minutes it counts,
    /// rounded up per run, times its rate; for a rented machine, a session's cost at
    /// list price, in the budget's currency.
    pub billed_minutes: f64,
    /// A rented machine's session: core-seconds and GB-seconds of memory, to compare
    /// with the provider's own usage report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_started: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gb_seconds: Option<f64>,
}

impl State {
    pub(crate) fn path() -> PathBuf {
        match std::env::var_os("XT_STATE_DIR") {
            Some(p) => PathBuf::from(p),
            None => std::env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| config::home().join(".local").join("state"))
                .join("crosstown"),
        }
    }

    pub fn open() -> Result<State> {
        Self::at(Self::path())
    }

    pub fn at(root: PathBuf) -> Result<State> {
        for d in ["slots", "queue", "runs", "holds", "ledger", "ssh", "machines", "capacity"] {
            fs::create_dir_all(root.join(d)).with_context(|| format!("can't make {}", root.join(d).display()))?;
        }
        let _ = fs::set_permissions(root.join("ssh"), std::os::unix::fs::PermissionsExt::from_mode(0o700));
        Ok(State { root })
    }

    // Slots

    fn slot_dir(&self, target: &str) -> PathBuf {
        self.root.join("slots").join(target)
    }

    /// Take slot n of a target if it's free.
    pub fn try_slot(&self, target: &str, n: u32) -> Result<Option<Lock>> {
        let dir = self.slot_dir(target);
        fs::create_dir_all(&dir)?;
        let file = open_lock_file(&dir.join(format!("{n}.lock")))?;
        Ok(if flock(&file, false)? { Some(Lock { file, worker: None }) } else { None })
    }

    /// Caller locks vanish on a crash. A pending CI job must keep its slot
    /// until reconciliation, even after the caller's process has gone.
    fn occupied(&self, note: &str) -> bool {
        let Some(id) = note.split_whitespace().nth(1) else { return false };
        if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return false;
        }
        self.read_meta(id).is_ok_and(|m| {
            m.state == RunState::Running
                && (m.ci.is_some() || (m.container() && crate::kind::container::pending(self, id)))
        }) || local::occupied(self, id)
    }

    /// The free slots of a target, by trying each lock and letting it go.
    pub fn free_slots(&self, target: &str, capacity: u32) -> Result<Vec<u32>> {
        let leases = crate::lease::active(self)?;
        let mut free = Vec::new();
        for n in 1..=capacity {
            if !leases.iter().any(|l| l.target == target && l.slot == n)
                && let Some(lock) = self.try_slot(target, n)?
                && !self.occupied(&lock.note()?)
            {
                free.push(n);
            }
        }
        Ok(free)
    }

    /// Who holds slot n: its note, if it's held.
    pub fn slot_holder(&self, target: &str, n: u32) -> Result<Option<String>> {
        if let Some(lock) = self.try_slot(target, n)? {
            let note = lock.note()?;
            if self.occupied(&note) {
                return Ok(Some(note));
            }
            return Ok(crate::lease::active(self)?
                .into_iter()
                .find(|l| l.target == target && l.slot == n)
                .map(|l| format!("0 {} {}\n", l.id, l.granted_us / 1_000_000)));
        }
        Ok(Some(fs::read_to_string(self.slot_dir(target).join(format!("{n}.lock"))).unwrap_or_default()))
    }

    /// The workspace slot n last ran, and when.
    pub fn slot_last(&self, target: &str, n: u32) -> Option<(String, u64)> {
        let text = fs::read_to_string(self.slot_dir(target).join(format!("{n}.last"))).ok()?;
        let (ws, when) = text.trim().split_once(' ')?;
        Some((ws.to_string(), when.parse().ok()?))
    }

    pub fn slot_key(&self, target: &str, n: u32) -> Option<String> {
        let data = fs::read(self.slot_dir(target).join(format!("{n}.cache"))).ok()?;
        let (ws, when, key): (String, u64, String) = serde_json::from_slice(&data).ok()?;
        (self.slot_last(target, n)? == (ws, when) && !key.is_empty()).then_some(key)
    }

    pub fn set_slot_last(&self, target: &str, n: u32, workspace: &str, key: Option<&String>) -> Result<()> {
        // Preserve the original .last layout for clients sharing this queue.
        let when = time::now_s();
        let key = key.map_or("", String::as_str);
        write_atomic(&self.slot_dir(target).join(format!("{n}.cache")), &serde_json::to_vec(&(workspace, when, key))?)?;
        write_atomic(&self.slot_dir(target).join(format!("{n}.last")), format!("{workspace} {when}\n").as_bytes())?;
        Ok(())
    }

    /// A directory of its own for slot n on this machine.
    pub fn local_slot_dir(&self, target: &str, n: u32) -> PathBuf {
        self.slot_dir(target).join(format!("s{n}"))
    }

    // Holds

    /// Why a target is held, if it is. A hold xt set for a while (`hold_for`) lapses by
    /// itself; one set by `xt hold` stays until `xt release`.
    pub fn hold_reason(&self, target: &str) -> Option<String> {
        let text = fs::read_to_string(self.root.join("holds").join(target)).ok()?;
        Self::describe_hold(&text)
    }

    fn describe_hold(text: &str) -> Option<String> {
        let text = text.trim();
        if let Some(rest) = text.strip_prefix("until ") {
            let (until, reason) = rest.split_once(' ').unwrap_or((rest, ""));
            let until: u64 = until.parse().ok()?;
            if time::now_s() >= until {
                return None;
            }
            return Some(format!("{reason} (for {} more)", crate::duration::format(until - time::now_s())));
        }
        Some(text.to_string())
    }

    /// Keep the revision stable as a temporary hold counts down. Hash the
    /// absolute expiry and reason, not the human-readable time remaining.
    pub fn hold_snapshot(&self, target: &str) -> Result<(Option<String>, String)> {
        let text = match fs::read_to_string(self.root.join("holds").join(target)) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let reason = text.as_deref().and_then(Self::describe_hold);
        let active = text.filter(|_| reason.is_some());
        let bytes = serde_json::to_vec(&(target, active))?;
        let hash = ring::digest::digest(&ring::digest::SHA256, &bytes);
        Ok((reason, crate::identity::hex(hash.as_ref())))
    }

    pub fn change_hold(&self, target: &str, revision: &str, hold: bool) -> Result<()> {
        let _guard = self.lock("holds.lock")?;
        let (reason, latest) = self.hold_snapshot(target)?;
        ensure!(revision == latest && reason.is_some() != hold, "target hold changed");
        if hold {
            self.write_hold(target, "Held from the local console")
        } else {
            ensure!(self.remove_hold(target)?, "target no longer held");
            Ok(())
        }
    }

    pub fn hold(&self, target: &str, reason: &str) -> Result<()> {
        let _guard = self.lock("holds.lock")?;
        self.write_hold(target, reason)
    }

    fn write_hold(&self, target: &str, reason: &str) -> Result<()> {
        write_atomic(&self.root.join("holds").join(target), format!("{reason}\n").as_bytes())?;
        Ok(())
    }

    /// Hold a target for a while, unless someone holds it already.
    pub fn hold_for(&self, target: &str, secs: u64, reason: &str) -> Result<()> {
        let _guard = self.lock("holds.lock")?;
        let path = self.root.join("holds").join(target);
        if fs::read_to_string(&path).is_ok_and(|s| !s.starts_with("until ")) {
            return Ok(());
        }
        write_atomic(&path, format!("until {} {reason}\n", time::now_s() + secs).as_bytes())?;
        Ok(())
    }

    /// An flock on a file of its own under the state dir, held as long as the value lives.
    pub fn lock(&self, rel: &str) -> Result<Lock> {
        let path = self.root.join(rel);
        let file = open_lock_file(&path).with_context(|| format!("can't open {}", path.display()))?;
        flock(&file, true)?;
        Ok(Lock { file, worker: None })
    }

    pub fn try_lock(&self, rel: &str) -> Result<Option<Lock>> {
        let file = open_lock_file(&self.root.join(rel))?;
        Ok(flock(&file, false)?.then_some(Lock { file, worker: None }))
    }

    pub fn release(&self, target: &str) -> Result<bool> {
        let _guard = self.lock("holds.lock")?;
        self.remove_hold(target)
    }

    fn remove_hold(&self, target: &str) -> Result<bool> {
        match fs::remove_file(self.root.join("holds").join(target)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    // Queue

    /// The lock every allocation happens under.
    pub fn queue_lock(&self) -> Result<Lock> {
        let file = open_lock_file(&self.root.join("queue.lock"))?;
        flock(&file, true)?;
        Ok(Lock { file, worker: None })
    }

    fn ticket_path(&self, t: &Ticket) -> PathBuf {
        self.root.join("queue").join(format!("{:020}-{}.json", t.order_us, t.id))
    }

    pub fn write_ticket(&self, t: &Ticket) -> Result<()> {
        write_atomic(&self.ticket_path(t), &serde_json::to_vec(t)?)?;
        Ok(())
    }

    pub fn remove_ticket(&self, t: &Ticket) {
        let _ = fs::remove_file(self.ticket_path(t));
    }

    pub fn has_ticket(&self, t: &Ticket) -> bool {
        self.ticket_path(t).exists()
    }

    /// Live tickets, oldest place first. A dead process's ticket is removed.
    pub fn tickets(&self) -> Result<Vec<Ticket>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.root.join("queue"))? {
            let path = entry?.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Ok(data) = fs::read(&path) else { continue };
            let Ok(t) = serde_json::from_slice::<Ticket>(&data) else { continue };
            if self.owner_alive(&t.id) {
                out.push(t);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
        out.sort_by(|a, b| (a.order_us, &a.id).cmp(&(b.order_us, &b.id)));
        Ok(out)
    }

    // Runs

    pub fn run_dir(&self, id: &str) -> PathBuf {
        self.root.join("runs").join(id)
    }

    /// A new run: an id nobody else has (its directory made exclusively), and
    /// the owner lock that says this process is alive for as long as it's held.
    pub fn reserve_run(&self) -> Result<(String, Lock)> {
        for _ in 0..100 {
            let id = time::run_id();
            match fs::DirBuilder::new().mode(0o700).create(self.run_dir(&id)) {
                Ok(()) => {
                    let file = open_lock_file(&self.run_dir(&id).join("owner"))?;
                    ensure!(flock(&file, false)?, "run {id} already has an owner");
                    return Ok((id, Lock { file, worker: None }));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).context("can't make the run's directory"),
            }
        }
        anyhow::bail!("can't find a free run id")
    }

    /// Is the xt that owns this run still running? Its owner lock says so: a
    /// lock dies with its process, so a reused pid can never pass for it.
    pub fn owner_alive(&self, id: &str) -> bool {
        self.owner_gone(id).is_ok_and(|gone| !gone)
    }

    /// Recovery needs positive proof. An inaccessible lock tells us nothing.
    pub fn owner_gone(&self, id: &str) -> Result<bool> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.run_dir(id).join("owner"))
            .with_context(|| format!("can't verify the owner of run {id}"))?;
        Ok(flock(&file, false)?)
    }

    /// What a run started somewhere (a process group, a provider's run): kept so
    /// that whatever finds the run orphaned can stop it.
    pub fn remote(&self, id: &str) -> serde_json::Map<String, serde_json::Value> {
        fs::read(self.run_dir(id).join("remote.json"))
            .ok()
            .and_then(|d| serde_json::from_slice(&d).ok())
            .unwrap_or_default()
    }

    /// Signal a run's xt, only if it's still the one that owns the run.
    pub fn signal_owner(&self, m: &RunMeta, sig: i32) -> bool {
        if !self.owner_alive(&m.id) {
            return false;
        }
        // The group owner hosts all its parts. Never send a process-wide
        // signal for one child.
        if m.shard.as_ref().is_some_and(|s| s.index != 0) {
            return sig == libc::SIGTERM && fs::write(self.run_dir(&m.id).join("shard-stop"), []).is_ok();
        }
        // Never allow an invalid record to select a process group.
        let Ok(pid) = libc::pid_t::try_from(m.pid) else { return false };
        // SAFETY: the owner lock is held, so this pid is still that run's xt.
        pid > 1 && unsafe { libc::kill(pid, sig) == 0 }
    }

    pub fn log_path(&self, id: &str) -> PathBuf {
        self.run_dir(id).join("log")
    }

    // The owner lock lasts the whole run. A separate, short-lived lock serializes
    // changes to meta.json, whose inode is replaced on every atomic write.
    fn meta_lock(&self, id: &str) -> Result<Lock> {
        self.lock(&format!("runs/{id}/meta.lock"))
    }

    pub fn create_run(&self, m: &RunMeta) -> Result<()> {
        let _lock = self.meta_lock(&m.id)?;
        let path = self.run_dir(&m.id).join("meta.json");
        ensure!(m.state == RunState::Queued, "run {} must start queued", m.id);
        ensure!(!path.try_exists()?, "run {} already exists", m.id);
        write_atomic(&path, &serde_json::to_vec_pretty(m)?)?;
        Ok(())
    }

    /// An SSH offer reserves resources while the command is still queued.
    /// Only the holder of the slot may advance it to running.
    pub fn offer_claim(&self, m: &mut RunMeta, offer: Option<(&str, u32, crate::admission::Claim)>) -> Result<()> {
        ensure!(m.state == RunState::Queued, "only queued runs can change offers");
        self.update_meta(m, RunState::Queued, |r| {
            r.target = offer.as_ref().map(|v| v.0.to_owned());
            r.slot = offer.as_ref().map(|v| v.1);
            r.claim = offer.map(|v| v.2);
            Ok(())
        })
    }

    /// Only commit from the exact record the caller observed. In particular a
    /// delayed cancellation must never overwrite a command's recorded exit.
    pub fn transition(
        &self,
        m: &mut RunMeta,
        next: RunState,
        update: impl FnOnce(&mut RunMeta) -> Result<()>,
    ) -> Result<()> {
        ensure!(m.state.permits(next), "run {}: illegal transition {} -> {next}", m.id, m.state);
        self.update_meta(m, next, update)
    }

    fn update_meta(
        &self,
        m: &mut RunMeta,
        next: RunState,
        update: impl FnOnce(&mut RunMeta) -> Result<()>,
    ) -> Result<()> {
        let _lock = self.meta_lock(&m.id)?;
        let mut record = self.read_meta(&m.id)?;
        ensure!(record == *m, "run {}: stale transition {} -> {next}, now {}", m.id, m.state, record.state);
        update(&mut record)?;
        record.state = next;
        if !record.is_live() {
            if let Some(exec) = record.execution.as_mut()
                && exec.transport == "unconfirmed"
                && let Some(route) = ssh::LaunchRoute::load(self, &record.id)
                && record.target.as_ref() == Some(&route.target)
                && record.slot == Some(route.slot)
            {
                exec.transport = if route.relay { "relay" } else { "direct" }.into();
                exec.route_index = Some(route.index);
                exec.discovered = route.discovered.then_some(true);
            }
            let now = time::now_us();
            record.ended = Some(now / 1_000_000);
            record.ended_us = Some(now);
        }
        write_atomic(&self.run_dir(&m.id).join("meta.json"), &serde_json::to_vec_pretty(&record)?)?;
        *m = record;
        if !m.is_live()
            && let Err(e) = crate::identity::record::save(self, m)
        {
            // An unavailable signing key must not replay an executed command
            // or turn an already settled charge back into an open obligation.
            eprintln!("xt: signed record unavailable for {}: {e:#}", m.id);
        }
        Ok(())
    }

    pub fn read_meta(&self, id: &str) -> Result<RunMeta> {
        let data = fs::read(self.run_dir(id).join("meta.json")).with_context(|| format!("no run {id}"))?;
        let m: RunMeta = serde_json::from_slice(&data)?;
        ensure!(m.id == id, "run {id}: record belongs to {}", m.id);
        Ok(m)
    }

    /// Every run, oldest first.
    pub fn runs(&self) -> Result<Vec<RunMeta>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.root.join("runs"))? {
            let id = entry?.file_name().to_string_lossy().into_owned();
            if let Ok(m) = self.read_meta(&id) {
                out.push(m);
            }
        }
        // The random suffix of two IDs from one second has no time order.
        out.sort_by_key(|m| m.created_us.unwrap_or_else(|| m.created.saturating_mul(1_000_000)));
        Ok(out)
    }

    /// The run an id or a unique prefix of one names.
    pub fn find_run(&self, prefix: &str) -> Result<RunMeta> {
        let matches: Vec<RunMeta> = self.runs()?.into_iter().filter(|m| m.id.starts_with(prefix)).collect();
        match matches.len() {
            1 => Ok(matches.into_iter().next().unwrap_or_default()),
            0 => anyhow::bail!("no run {prefix}"),
            n => anyhow::bail!("{n} runs start with {prefix}"),
        }
    }

    /// A running orphan still identifies work we may need to clean up.
    pub fn prune_runs(&self, days: u64) {
        let cutoff = time::now_s().saturating_sub(days * 86400);
        if let Ok(runs) = self.runs() {
            for m in runs.iter().filter(|m| m.ended.unwrap_or(m.created) < cutoff) {
                if !m.is_live() || (m.state == RunState::Queued && self.owner_gone(&m.id).unwrap_or(false)) {
                    let _ = fs::remove_dir_all(self.run_dir(&m.id));
                }
            }
        }
    }

    // Ledger

    pub fn ledger_add(&self, e: &LedgerEntry) -> Result<()> {
        let _lock = self.lock("ledger.lock")?;
        self.append_ledger(&time::month(time::now_s()), e)
    }

    // A crash between appending the first month and removing an open
    // session must not bill that month twice when settlement resumes.
    pub(crate) fn ledger_session(&self, month: &str, e: &LedgerEntry) -> Result<()> {
        let _lock = self.lock("ledger.lock")?;
        if e.seconds > 0
            && self.read_ledger(month)?.iter().any(|old| {
                old.seconds > 0
                    && old.target == e.target
                    && old.run == e.run
                    && old.session_started == e.session_started
            })
        {
            return Ok(());
        }
        self.append_ledger(month, e)
    }

    fn append_ledger(&self, month: &str, e: &LedgerEntry) -> Result<()> {
        let path = self.root.join("ledger").join(format!("{month}.jsonl"));
        let mut f = OpenOptions::new().create(true).append(true).open(path)?;
        let mut line = serde_json::to_vec(e)?;
        line.push(b'\n');
        f.write_all(&line)?;
        if e.core_seconds.is_none() && !e.run.is_empty() && e.run.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            let dir = self.run_dir(&e.run);
            if dir.is_dir()
                && let Err(err) = write_atomic(&dir.join("charge.json"), &line)
            {
                eprintln!("xt: charge recorded in ledger, could not save run copy: {err}");
            }
        }
        Ok(())
    }

    fn read_ledger(&self, month: &str) -> Result<Vec<LedgerEntry>> {
        let path = self.root.join("ledger").join(format!("{month}.jsonl"));
        let data = match fs::read_to_string(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("can't read {}", path.display())),
        };
        data.lines()
            .map(|l| serde_json::from_str(l).with_context(|| format!("invalid entry in {}", path.display())))
            .collect()
    }

    pub fn ledger(&self, month: &str) -> Result<Vec<LedgerEntry>> {
        let _lock = self.lock("ledger.lock")?;
        self.read_ledger(month)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_slot_isnt_free_and_frees_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let s = State::at(dir.path().to_path_buf()).unwrap();
        let mut held = s.try_slot("box", 2).unwrap().unwrap();
        held.write_note("123 run-a").unwrap();
        assert_eq!(s.free_slots("box", 3).unwrap(), vec![1, 3]);
        assert_eq!(s.slot_holder("box", 2).unwrap().as_deref(), Some("123 run-a"));
        drop(held);
        // A process another test thread spawns shares the lock until its exec, so allow a moment.
        let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while s.free_slots("box", 3).unwrap() != vec![1, 2, 3] && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(s.free_slots("box", 3).unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn tickets_sort_by_place_and_dead_ones_go() {
        let dir = tempfile::tempdir().unwrap();
        let s = State::at(dir.path().to_path_buf()).unwrap();
        let t = |id: &str, order: u64| Ticket {
            recovering: Default::default(),
            refused: vec![],
            demand: Default::default(),
            id: id.into(),
            pid: std::process::id(),
            order_us: order,
            eligible: vec![],
            pay_after_us: None,
            workspace: "w".into(),
            key: "k".into(),
            timeout_secs: None,
        };
        let (b, _b_owner) = s.reserve_run().unwrap();
        let (a, _a_owner) = s.reserve_run().unwrap();
        // A run whose owner lock nobody holds: its xt is gone.
        fs::create_dir_all(s.run_dir("dead")).unwrap();
        fs::write(s.run_dir("dead").join("owner"), "").unwrap();
        s.write_ticket(&t(&b, 2)).unwrap();
        s.write_ticket(&t(&a, 5)).unwrap();
        s.write_ticket(&t("dead", 1)).unwrap();
        let ids: Vec<String> = s.tickets().unwrap().into_iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![b, a]);
        assert_eq!(fs::read_dir(dir.path().join("queue")).unwrap().count(), 2);
    }

    #[test]
    fn run_ids_are_reserved_and_owners_tracked() {
        let dir = tempfile::tempdir().unwrap();
        let s = State::at(dir.path().to_path_buf()).unwrap();
        let mut seen = std::collections::BTreeSet::new();
        let mut owners = Vec::new();
        for _ in 0..200 {
            let (id, owner) = s.reserve_run().unwrap();
            assert!(seen.insert(id));
            owners.push(owner);
        }
        let first = seen.iter().next().unwrap().clone();
        assert!(s.owner_alive(&first));
        owners.clear();
        assert!(!s.owner_alive(&first), "a dropped owner lock means the run's xt is gone");
        assert!(!s.owner_alive("never-made"));
    }

    #[test]
    fn run_states_keep_the_existing_json_and_terminal_states_stay_final() {
        use RunState::*;
        let states =
            [Queued, Running, Done, Cancelled, Timeout, Failed, Replaced, Refused, Unavailable, Preempted, Unreachable];
        let names = [
            "queued",
            "running",
            "done",
            "cancelled",
            "timeout",
            "failed",
            "replaced",
            "refused",
            "unavailable",
            "preempted",
            "unreachable",
        ];
        for (state, name) in states.into_iter().zip(names) {
            assert_eq!(serde_json::to_value(state).unwrap(), name);
            assert_eq!(state.to_string(), name);
            assert_eq!(serde_json::from_value::<RunState>(serde_json::json!(name)).unwrap(), state);
            if !matches!(state, Queued | Running) {
                assert!(states.iter().all(|next| !state.permits(*next)));
            }
        }
        assert!(serde_json::from_str::<RunState>(r#""unknown""#).is_err());
    }

    #[test]
    fn failure_filter_distinguishes_a_command_exit_from_an_interruption() {
        use RunState::*;
        assert!(Done.failed(Some(1)));
        assert!(!Done.failed(Some(0)) && !Done.failed(None));
        for state in [Failed, Timeout, Unavailable, Refused] {
            assert!(state.failed(None) && state.failed(Some(125)));
        }
        for state in [Queued, Running, Cancelled, Replaced, Preempted, Unreachable] {
            assert!(!state.failed(None) && !state.failed(Some(125)));
        }
    }

    #[test]
    fn failed_transition_does_not_change_either_copy_of_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::at(dir.path().into()).unwrap();
        let (id, _owner) = state.reserve_run().unwrap();
        let mut m = RunMeta { id, ..Default::default() };
        state.create_run(&m).unwrap();
        assert!(state.create_run(&m).is_err());
        let err = state.transition(&mut m, RunState::Done, |_| panic!("illegal move acted")).unwrap_err();
        assert!(err.to_string().contains("queued -> done"));
        // Force the atomic write to fail, even when the test runs as root.
        let tmp = state.run_dir(&m.id).join(format!("meta.tmp{}", std::process::id()));
        fs::create_dir(&tmp).unwrap();
        let initial = m.clone();
        assert!(
            state
                .transition(&mut m, RunState::Running, |record| {
                    record.target = Some("box".into());
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(m, initial);
        assert_eq!(state.read_meta(&m.id).unwrap(), initial);
        fs::remove_dir(tmp).unwrap();
        state.transition(&mut m, RunState::Running, |_| Ok(())).unwrap();
        assert_eq!(m.state, RunState::Running);
    }

    #[test]
    fn competing_finishers_only_act_once_and_cannot_rewrite_the_winner() {
        use std::sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        let dir = tempfile::tempdir().unwrap();
        let state = State::at(dir.path().into()).unwrap();
        let (id, _owner) = state.reserve_run().unwrap();
        let mut m = RunMeta { id, ..Default::default() };
        state.create_run(&m).unwrap();
        state.transition(&mut m, RunState::Running, |_| Ok(())).unwrap();
        let start = Barrier::new(2);
        let actions = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let finishers = [RunState::Cancelled, RunState::Done].map(|next| {
                let mut copy = m.clone();
                let (state, start, actions) = (&state, &start, &actions);
                scope.spawn(move || {
                    start.wait();
                    state
                        .transition(&mut copy, next, |record| {
                            actions.fetch_add(1, Ordering::SeqCst);
                            record.exit = (next == RunState::Done).then_some(3);
                            Ok(())
                        })
                        .map(|()| copy)
                })
            });
            let mut results = finishers.map(|t| t.join().unwrap());
            if results[0].is_err() {
                results.swap(0, 1);
            }
            let [win, lose] = results;
            let winner = win.unwrap();
            assert!(winner.ended.is_some());
            assert_eq!(state.read_meta(&m.id).unwrap(), winner);
            assert!(lose.unwrap_err().to_string().contains("stale transition"));
            assert_eq!(actions.load(Ordering::SeqCst), 1);
        });
    }
}
