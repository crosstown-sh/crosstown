use super::{Binding, Challenge, Launch, Request, Runtime, SignedTicket, Status, lending, worker};
use crate::{
    admission::{Claim, Demand, Fit, Machine, Resources, Slots, Used},
    capacity,
    classify::Class,
    config, duration,
    state::write_atomic,
    time,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufRead, Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    lend: Option<super::Lending>,
    #[serde(default)]
    minimum_runtime: Runtime,
    #[serde(default)]
    wake: BTreeMap<String, crate::wake::Device>,
    #[serde(default)]
    ssh_keys: Vec<String>,
    slots: Slots,
    #[serde(default)]
    reserve: Resources,
    #[serde(default, deserialize_with = "crate::availability::idle_for")]
    idle_for: Option<u64>,
    hours: Option<time::Hours>,
    on_battery: Option<bool>,
    agent_max_wait: Option<String>,
    trust: Option<worker::Trust>,
}

// The listener sets the authenticated public key on its private helper.
// A missing policy must never downgrade that helper to unsigned execution.
fn check_caller(signer: Option<&str>) -> Result<()> {
    if let Some(key) = std::env::var_os("XT_DIRECT_CALLER") {
        ensure!(signer.is_some_and(|id| id == key), "direct worker requires the channel signer");
    }
    Ok(())
}

impl Policy {
    fn read(work: &Path) -> Result<Self> {
        let policy = Self::parse(&fs::read_to_string(work.join("queue.toml")).context("worker needs queue.toml")?)?;
        ensure!(
            policy.lend.is_none() || work == Path::new(super::SERVICE_WORK),
            "lending requires the installed VM worker"
        );
        Ok(policy)
    }

    fn parse(value: &str) -> Result<Self> {
        let mut p: Self = toml::from_str(value).context("invalid queue.toml")?;
        if let Some(lend) = p.lend {
            lend.validate()?;
            ensure!(
                p.trust.is_some() && p.minimum_runtime == Runtime::Vm && p.ssh_keys.is_empty(),
                "lending requires a signed VM-only queue"
            );
            ensure!(
                p.idle_for.is_none() && p.hours.is_none() && p.on_battery.is_none(),
                "put owner checks in [lend] only"
            );
            p.idle_for = Some(lend.idle_for);
            p.hours = lend.hours;
            p.on_battery = Some(false);
        }
        ensure!((1..=65536).contains(&p.slots.total()), "invalid worker capacity");
        if let Slots::Classes(limits) = &p.slots {
            ensure!(limits.iter().all(|(c, n)| *c != Class::Pass && *n > 0), "invalid class slots");
        }
        for (name, device) in &p.wake {
            ensure!(config::valid_name(name) && name.len() <= 255 && !name.starts_with('.'), "invalid wake target");
            device.validate().context("invalid wake destination")?;
        }
        crate::availability::validate(p.idle_for, p.on_battery)?;
        Ok(p)
    }

    fn console(&self) -> crate::availability::Console {
        crate::availability::Console::sample(crate::availability::needs_idle(self.hours, self.idle_for))
    }

    fn owner_wait(&self) -> Option<&'static str> {
        self.console().waiting(self.hours, self.idle_for, self.on_battery)
    }

    fn paused(&self, run: &Path) -> Result<bool> {
        Ok(self.lend.is_some() && lending::paused(run)?)
    }

    fn authority(&self) -> Result<Option<worker::Worker>> {
        self.trust.as_ref().map(worker::Trust::open).transpose()
    }

    fn verify(&self, work: &Path, binding: Option<&Binding>, launch: &Launch) -> Result<()> {
        self.minimum_runtime.require(launch.runtime)?;
        if let Some(lend) = self.lend {
            ensure!(std::env::var_os("XT_DIRECT_CALLER").is_some(), "lending requires the direct service channel");
            lend.fits(self.slots.total(), launch.vm.as_ref().context("lending requires a VM")?.resources())?;
        }
        check_caller(binding.map(|b| b.signer.as_str()))?;
        match (self.authority()?, binding, launch.signature) {
            (Some(worker), Some(b), Some(signature)) => {
                worker.recheck(b)?;
                b.verify(work, &launch.operation, signature)
            }
            (None, None, None) => Ok(()),
            _ => bail!("worker requires a matching signed launch"),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Place {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vm: Option<crate::worker_vm::Offer>,
    request: Request,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<Binding>,
    received: u64,
    offer: Option<(u32, Claim)>,
}

#[derive(Serialize, Deserialize, Default)]
struct Book {
    waiting: Vec<Place>,
    active: BTreeMap<u32, (Class, Claim)>,
}

// The short book transaction never waits for a physical slot, a client
// or a network read. Worker time and append order are authoritative.
struct Transaction {
    dir: PathBuf,
    book: Book,
    _serial: File,
}

fn open(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

fn busy(f: &File) -> Result<bool> {
    match f.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

impl Transaction {
    fn begin(work: &Path) -> Result<Self> {
        let dir = work.join("run");
        let serial = open(&dir.join("worker-queue.lock"))?;
        serial.lock()?;
        let mut book: Book = match fs::read(dir.join("worker-queue.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Book::default(),
            Err(e) => return Err(e.into()),
        };
        let mut removed = false;
        for i in (0..book.waiting.len()).rev() {
            ensure!(valid_turn(&book.waiting[i].request.turn), "invalid worker queue entry");
            let path = owner(&dir, &book.waiting[i].request.turn);
            if !busy(&open(&path)?)? {
                book.waiting.remove(i);
                fs::remove_file(path)?;
                removed = true;
            }
        }
        let tx = Self { dir, book, _serial: serial };
        if removed {
            tx.save()?;
        }
        Ok(tx)
    }
    fn save(&self) -> Result<()> {
        write_atomic(&self.dir.join("worker-queue.json"), &serde_json::to_vec(&self.book)?).context("save worker queue")
    }
}

fn owner(dir: &Path, turn: &str) -> PathBuf {
    dir.join(format!("waiting-{turn}"))
}

pub(super) fn valid_turn(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn register(work: &Path, bytes: &[u8], challenge: Option<&str>) -> Result<(String, File)> {
    let policy = Policy::read(work)?;
    let (request, binding) = match (policy.authority()?, challenge) {
        (Some(worker), Some(turn)) => {
            let SignedTicket { request, signer, signature } = serde_json::from_slice(bytes)?;
            ensure!(request.turn == turn, "wrong worker challenge");
            let b = worker.authorize(&signer, request.agent)?;
            b.verify(work, &("queue", &request), &signature)?;
            (request, Some(b))
        }
        (None, None) => (serde_json::from_slice(bytes)?, None),
        (None, Some(_)) => bail!("signed worker needs [trust] in queue.toml"),
        (Some(_), None) => bail!("worker requires a signed ticket, configure worker_device"),
    };
    check_caller(binding.as_ref().map(|b| b.signer.as_str()))?;
    policy.minimum_runtime.require(request.runtime)?;
    let vm = match (request.runtime, request.vm_image.as_deref()) {
        (Runtime::Vm, Some(id)) if request.cache_key.is_none() => Some(crate::worker_vm::probe(work, id)?),
        (Runtime::Vm, _) | (_, Some(_)) => bail!("invalid worker VM ticket"),
        _ => None,
    };
    if let Some(lend) = policy.lend {
        lend.fits(policy.slots.total(), vm.as_ref().context("lending requires a VM")?.resources())?;
    }
    let turn = request.turn.clone();
    ensure!(
        request.version == 1
            && valid_turn(&request.turn)
            && request.id.len() <= 64
            && config::valid_name(&request.id)
            && request.workspace.len() <= 255
            && config::valid_name(&request.workspace)
            && request.cache_key.as_ref().is_none_or(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit())),
        "invalid worker ticket"
    );
    ensure!((1..=policy.slots.total()).contains(&request.slots), "client slot count exceeds worker capacity");
    let mut tx = Transaction::begin(work)?;
    ensure!(!tx.draining()?, "worker is draining");
    ensure!(!policy.paused(&tx.dir)?, "{}", lending::REASON);
    ensure!(tx.book.waiting.len() < 1024, "worker queue full");
    ensure!(
        !tx.book.waiting.iter().any(|p| p.request.id == request.id || p.request.turn == request.turn),
        "duplicate worker ticket"
    );
    let file = open(&owner(&tx.dir, &request.turn))?;
    file.try_lock()?;
    tx.book.waiting.push(Place { vm, request, binding, received: time::now_us(), offer: None });
    tx.save()?;
    Ok((turn, file))
}

impl Book {
    fn schedule(
        &mut self,
        dir: &Path,
        policy: &Policy,
        mut machine: Machine,
        now: u64,
        mine: &str,
    ) -> Result<(Status, bool)> {
        let authority = policy.authority()?;
        let mut free = BTreeSet::new();
        let mut changed = false;
        let offered = self.waiting.iter().filter_map(|p| p.offer.as_ref().map(|(n, _)| *n)).collect::<BTreeSet<_>>();
        for n in 1..=machine.slots {
            // An offered slot is already accounted for. Don't contend
            // with its keeper's nonblocking lock during handoff.
            if offered.contains(&n) {
                continue;
            }
            if busy(&open(&dir.join(format!("{n}.lock")))?)? {
                if let Some((class, claim)) = self.active.get(&n) {
                    machine.used.consume(*class, claim);
                }
            } else {
                changed |= self.active.remove(&n).is_some();
                free.insert(n);
            }
        }
        for place in &self.waiting {
            if let Some((_, claim)) = &place.offer {
                machine.used.consume(place.request.class, claim);
            }
        }
        let promote = duration::parse(policy.agent_max_wait.as_deref().unwrap_or("10m"))?.saturating_mul(1_000_000);
        let mut status = Status::Waiting { reason: "no free worker slot".into() };
        let mut ahead = 0;
        for priority in [true, false] {
            for p in &mut self.waiting {
                let req = &p.request;
                if (!req.agent || now.saturating_sub(p.received) >= promote) != priority {
                    continue;
                }
                let own = req.turn == mine;
                let check = match (&authority, &p.binding) {
                    (Some(a), Some(b)) => a.recheck(b),
                    (None, None) => Ok(()),
                    _ => Err(anyhow::anyhow!("worker trust policy changed")),
                };
                if let Err(e) = check.and_then(|_| policy.minimum_runtime.require(req.runtime)) {
                    if own {
                        status = Status::Refused { reason: e.to_string() };
                    }
                    continue;
                }
                if let Some((slot, _)) = p.offer {
                    if own {
                        status = Status::Ready { slot };
                    }
                    continue;
                }
                let demand = Demand { class: req.class, needs: req.needs, ..Default::default() };
                machine.guest = p.vm.as_ref().map(crate::worker_vm::Offer::resources);
                machine.peaks = req.peak.map(|v| (String::new(), v)).into_iter().collect();
                match machine.fit(&demand) {
                    Fit::Impossible(reason) => {
                        if own {
                            status = Status::Refused { reason };
                        }
                    }
                    Fit::Busy(reason) => {
                        if own {
                            status = Status::Waiting { reason };
                        }
                    }
                    Fit::Ready(claim) => {
                        let best = free.range(..=req.slots).copied().min_by_key(|n| {
                            let old = fs::read_to_string(dir.join(format!("{n}.workspace"))).ok();
                            let warm = old.as_ref() == Some(&req.workspace);
                            let exact = warm
                                && req.cache_key.as_ref().is_some_and(|k| {
                                    fs::read_to_string(dir.join(format!("{n}.cache"))).as_ref().ok() == Some(k)
                                });
                            (!exact, !warm, old.is_some(), *n)
                        });
                        if let Some(slot) = best {
                            machine.used.consume(req.class, &claim);
                            free.remove(&slot);
                            p.offer = Some((slot, claim));
                            changed = true;
                            if own {
                                status = Status::Ready { slot };
                            }
                        } else {
                            if own {
                                status = Status::Waiting { reason: format!("no free worker slot, {ahead} ahead") };
                            }
                            ahead += 1;
                        }
                    }
                }
            }
        }
        Ok((status, changed))
    }
}

fn sample(work: &Path, policy: &Policy, console: crate::availability::Console) -> Result<Machine> {
    Ok(Machine {
        guest: None,
        owner_wait: console.waiting(policy.hours, policy.idle_for, policy.on_battery),
        reading: capacity::read(work, vec![])?,
        slots: policy.slots.total(),
        reserve: policy.reserve,
        limits: match &policy.slots {
            Slots::Classes(c) => c.clone(),
            _ => BTreeMap::new(),
        },
        peaks: BTreeMap::new(),
        used: Used::default(),
    })
}

fn check(work: &Path, turn: &str) -> Result<Option<Status>> {
    let policy = Policy::read(work)?;
    let machine = sample(work, &policy, policy.console())?;
    let mut tx = Transaction::begin(work)?;
    if !tx.book.waiting.iter().any(|p| p.request.turn == turn) {
        return Ok(None);
    }
    // Refuse even outstanding offers. A paused worker must be drainable
    // without granting a waiting ticket permission to start.
    if policy.paused(&tx.dir)? {
        return Ok(Some(Status::Refused { reason: lending::REASON.into() }));
    }
    let (status, changed) = tx.book.schedule(&tx.dir, &policy, machine, time::now_us(), turn)?;
    if changed {
        tx.save()?;
    }
    Ok(Some(status))
}

/// Authorise discovery and attachment against the worker's current signed
/// policy. Only the listener supplies the caller. The session's original
/// binding must still be valid, including the full agent grant.
pub struct SessionAccess {
    caller: String,
    worker: worker::Worker,
    pub slots: u32,
}

/// The queue owner defines the MAC and destination on this LAN. Independent
/// clients share one cooldown. Signed requests expire before it can elapse.
pub fn wake(work: &Path, target: &str, proof: &[String]) -> Result<bool> {
    use std::os::unix::fs::DirBuilderExt;
    ensure!(work.is_absolute(), "absolute worker directory required");
    let policy = Policy::read(work)?;
    match (policy.authority()?, proof) {
        (Some(worker), [at, signer, signature]) => {
            check_caller(Some(signer))?;
            let stamp = at.parse::<u64>()?;
            ensure!(time::now_s().abs_diff(stamp) <= 20, "expired wake request");
            let binding = worker.authorize_wake(signer, target)?;
            binding.verify(work, &("wake", target, stamp), signature)?;
        }
        (None, []) => check_caller(None)?,
        _ => bail!("wrong wake credentials"),
    }
    let device = policy.wake.get(target).context("wake target not configured here")?;
    let run = work.join("run");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&run)?;
    ensure!(run.symlink_metadata()?.is_dir(), "invalid worker run directory");
    let lock = open(&run.join("wake.lock"))?;
    lock.lock()?;
    ensure!(!run.join("worker-draining").try_exists()?, "worker is draining");
    let path = run.join(format!("wake-{}", device.key()));
    let now = time::now_s();
    match fs::read_to_string(&path) {
        Ok(last) if now.saturating_sub(last.parse::<u64>()?) < 60 => return Ok(false),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => (),
    }
    device.send()?;
    write_atomic(&path, now.to_string().as_bytes())?;
    Ok(true)
}

pub fn ssh_enabled(work: &Path, caller: &str) -> Result<bool> {
    let p = Policy::read(work)?;
    Ok(p.minimum_runtime.host() && p.ssh_keys.iter().any(|key| key == caller))
}

impl SessionAccess {
    pub fn editor(work: &Path) -> Result<Self> {
        let access = Self::open(work)?;
        ensure!(ssh_enabled(work, &access.caller)?, "SSH disabled for this key");
        Ok(access)
    }

    pub fn open(work: &Path) -> Result<Self> {
        let caller = std::env::var("XT_DIRECT_CALLER").context("requires a direct connection")?;
        let policy = Policy::read(work)?;
        policy.minimum_runtime.require(Runtime::Host)?;
        let worker = policy.authority()?.context("missing worker trust")?;
        worker.authorize(&caller, true)?;
        Ok(Self { caller, worker, slots: policy.slots.total() })
    }

    pub fn launch(&self, owner: &Binding, share: &[String]) -> Result<()> {
        ensure!(self.caller == owner.signer, "wrong session signer");
        self.worker.recheck(owner)?;
        ensure!(share.len() <= 32 && share.iter().all(|id| self.worker.member(id)), "invalid shared device");
        Ok(())
    }

    pub fn check(&self, owner: &Binding, share: &[String]) -> Result<()> {
        ensure!(
            self.caller == owner.signer || (self.worker.member(&self.caller) && share.contains(&self.caller)),
            "session unavailable"
        );
        self.worker.recheck(owner)
    }
}

/// The remote state path comes exclusively from worker policy.
pub(crate) fn service_policy(value: &str) -> Result<Option<(super::Lending, u32)>> {
    let policy = Policy::parse(value)?;
    ensure!(
        policy.minimum_runtime == Runtime::Vm && policy.ssh_keys.is_empty(),
        "the installed worker requires VM isolation and no SSH access"
    );
    policy.trust.context("a signed queue is required")?.endpoint()?;
    Ok(policy.lend.map(|lend| (lend, policy.slots.total())))
}

pub(crate) fn lending_policy(work: &Path) -> Result<Option<super::Lending>> {
    Ok(Policy::read(work)?.lend)
}

pub(crate) fn direct_policy(work: &Path, state: &crate::state::State) -> Result<(String, u32, bool, Runtime)> {
    let policy = Policy::read(work)?;
    let trust = policy.trust.context("direct workers require [trust] in queue.toml")?;
    let (enrolled, target) = trust.endpoint()?;
    ensure!(enrolled.root == state.root, "worker and listener must share an identity");
    Ok((target.into(), policy.slots.total(), trust.allow_agents, policy.minimum_runtime))
}

pub fn roster(work: &Path, target: &str, fingerprint: &str) -> Result<()> {
    ensure!(work.is_absolute(), "absolute worker directory required");
    let policy = Policy::read(work)?;
    let (state, name) = policy.trust.as_ref().context("signed worker needs [trust] in queue.toml")?.endpoint()?;
    ensure!(target == name, "wrong roster target");
    crate::identity::peer::ssh::serve(state, work, name, fingerprint)
}

// The owner lock lives only in this handler. EOF cancels the ticket. A
// killed handler loses its lock even if it never reaches normal cleanup.
pub fn serve(work: &Path, signed: bool) -> Result<()> {
    ensure!(work.is_absolute(), "absolute worker directory required");
    let challenge = if signed {
        let c = Challenge { turn: worker::challenge()? };
        let mut out = io::stdout().lock();
        writeln!(out, "{}", serde_json::to_string(&c)?)?;
        out.flush()?;
        Some(c.turn)
    } else {
        None
    };
    let mut input = io::stdin().lock();
    let mut bytes = Vec::new();
    (&mut input).take(4096).read_until(b'\n', &mut bytes)?;
    ensure!(bytes.last() == Some(&b'\n'), "incomplete worker ticket");
    let (turn, guard) = match register(work, &bytes, challenge.as_deref()) {
        Ok(guard) => guard,
        Err(e) => {
            let reason = format!("worker refused queue registration: {e}");
            writeln!(io::stdout(), "{}", serde_json::to_string(&Status::Refused { reason })?)?;
            return Ok(());
        }
    };
    let result = (|| {
        let mut last = None;
        let mut last_input = Instant::now();
        let mut last_report = Instant::now();
        loop {
            let Some(status) = check(work, &turn)? else { break };
            let ready = matches!(status, Status::Ready { .. });
            if last.as_ref() != Some(&status) || last_report.elapsed() >= Duration::from_secs(5) {
                let mut out = io::stdout().lock();
                writeln!(out, "{}", serde_json::to_string(&status)?)?;
                out.flush()?;
                if matches!(status, Status::Refused { .. }) {
                    break;
                }
                last = Some(status);
                last_report = Instant::now();
            }
            let mut fd = libc::pollfd { fd: input.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: the descriptor is held by input throughout poll.
            if unsafe { libc::poll(&mut fd, 1, 250) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            if fd.revents != 0 {
                let mut pulse = [0; 64];
                let n = input.read(&mut pulse)?;
                if n == 0 {
                    break;
                }
                ensure!(pulse[..n].iter().all(|v| *v == b'.'), "invalid worker heartbeat");
                last_input = Instant::now();
            }
            if last_input.elapsed() > Duration::from_secs(if ready { 300 } else { 30 }) {
                bail!("lost worker queue client");
            }
        }
        Ok(())
    })();
    drop(guard);
    // A concurrent reader may already have reaped the disconnected entry.
    let _tx = Transaction::begin(work)?;
    let _ = fs::remove_file(owner(&_tx.dir, &turn));
    result
}

impl Launch<'_> {
    // Tool and image preparation can take minutes. Keep the slot but read
    // the policy and verify the original signer again just before execution.
    pub fn confirm(&self, work: &Path, queued: bool, binding: Option<&Binding>) -> Result<()> {
        if !queued {
            ensure!(!work.join("queue.toml").try_exists()?, "worker queue enabled during preparation");
            return check_caller(None);
        }
        let policy = Policy::read(work)?;
        ensure!(self.slot <= policy.slots.total(), "worker capacity changed");
        policy.verify(work, binding, self)?;
        ensure!(!policy.paused(&work.join("run"))?, "{}", lending::REASON);
        if let Some(reason) = policy.owner_wait() {
            bail!("worker refused admission: {reason}");
        }
        Ok(())
    }
}

/// Consume exactly once, only while holding the physical run/lease lock.
/// A caller without a ticket cannot jump an installed queue.
pub fn claim<'a>(work: &'a Path, launch: &Launch, turn: Option<&str>) -> Result<Option<Active<'a>>> {
    let (slot, workspace, id) = (launch.slot, launch.workspace, launch.id);
    ensure!(launch.runtime != Runtime::Vm || turn.is_some(), "worker VM requires worker_queue = true");
    if launch.signature.is_none() && turn.is_none() && !work.join("queue.toml").try_exists()? {
        check_caller(None)?;
        ensure!(!work.join("run/worker-draining").try_exists()?, "worker is draining");
        return Ok(None);
    }
    let turn = turn.filter(|v| valid_turn(v)).context("this worker requires worker_queue = true")?;
    // An idle probe may involve IPC. Sample before locking and evaluate
    // against the current policy under the lock, including any new limits.
    let console = Policy::read(work)?.console();
    let mut tx = Transaction::begin(work)?;
    let policy = Policy::read(work)?;
    ensure!(slot <= policy.slots.total(), "worker capacity changed");
    ensure!(!policy.paused(&tx.dir)?, "{}", lending::REASON);
    let i = tx
        .book
        .waiting
        .iter()
        .position(|p| p.request.turn == turn && p.request.id == id && p.request.workspace == workspace)
        .context("worker offer expired or mismatched")?;
    let (n, _) = tx.book.waiting[i].offer.as_ref().context("worker has not granted a slot")?;
    ensure!(slot == *n, "wrong worker slot");
    let p = tx.book.waiting.remove(i);
    ensure!(launch.runtime == p.request.runtime, "worker ticket runtime does not match launch");
    ensure!(
        launch.vm == p.vm && launch.vm.as_ref().map(|o| &o.id) == p.request.vm_image.as_ref(),
        "worker VM offer changed"
    );
    policy.verify(work, p.binding.as_ref(), launch)?;
    let job = super::JobDemand { class: p.request.class, needs: p.request.needs, peak: p.request.peak };
    let claim =
        tx.admit(sample(work, &policy, console)?, slot, job, p.vm.as_ref().map(crate::worker_vm::Offer::resources))?;
    tx.book.active.insert(slot, (p.request.class, claim));
    tx.save()?;
    Ok(Some(Active { work, slot, binding: p.binding }))
}

// This guard must be dropped before the physical lock. After a crash the
// next scheduling pass instead detects a free slot and removes the claim.
pub struct Active<'a> {
    pub binding: Option<Binding>,
    work: &'a Path,
    slot: u32,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        if let Ok(mut tx) = Transaction::begin(self.work) {
            tx.book.active.remove(&self.slot);
            let _ = tx.save();
        }
    }
}

impl Transaction {
    // Check the worker's own policy again after transfer. A temporary
    // offer consumes resources until the physical lock takes over.
    fn admit(&self, mut machine: Machine, slot: u32, job: super::JobDemand, guest: Option<Resources>) -> Result<Claim> {
        machine.guest = guest;
        for (&other, (class, claim)) in &self.book.active {
            if other != slot && busy(&open(&self.dir.join(format!("{other}.lock")))?)? {
                machine.used.consume(*class, claim);
            }
        }
        for p in &self.book.waiting {
            if let Some((_, claim)) = &p.offer {
                machine.used.consume(p.request.class, claim);
            }
        }
        if let Some(peak) = job.peak {
            machine.peaks.insert(String::new(), peak);
        }
        match machine.fit(&Demand { class: job.class, needs: job.needs, ..Default::default() }) {
            Fit::Ready(claim) => Ok(claim),
            Fit::Busy(why) | Fit::Impossible(why) => bail!("worker refused admission: {why}"),
        }
    }
}

// A lease keeps its resources even between commands. During an exec the
// worker also accounts for the command's class and any larger requirement.
pub struct LeaseUse<'a> {
    work: &'a Path,
    slot: u32,
    idle: (Class, Claim),
}

impl Drop for LeaseUse<'_> {
    fn drop(&mut self) {
        if let Ok(mut tx) = Transaction::begin(self.work) {
            tx.book.active.insert(self.slot, self.idle.clone());
            let _ = tx.save();
        }
    }
}

pub fn leased<'a>(
    work: &'a Path,
    launch: &Launch,
    binding: Option<&Binding>,
    job: Option<super::JobDemand>,
) -> Result<Option<LeaseUse<'a>>> {
    let slot = launch.slot;
    if launch.signature.is_none() && binding.is_none() && job.is_none() && !work.join("queue.toml").try_exists()? {
        check_caller(None)?;
        return Ok(None);
    }
    let mut job = job.context("worker needs leased command demand")?;
    // An idle probe may involve IPC. Sample before locking and evaluate
    // against the current policy under the lock, including any new limits.
    let console = Policy::read(work)?.console();
    let mut tx = Transaction::begin(work)?;
    let policy = Policy::read(work)?;
    ensure!(slot <= policy.slots.total(), "worker capacity changed");
    ensure!(!policy.paused(&tx.dir)?, "{}", lending::REASON);
    policy.verify(work, binding, launch)?;
    let idle = tx.book.active.get(&slot).context("missing worker lease claim")?.clone();
    ensure!(idle.0 == Class::Pass, "lease has an unresolved command claim");
    let floor = idle.1.resources;
    job.needs.cpu = job.needs.cpu.max(floor.cpu);
    job.needs.disk = job.needs.disk.max(floor.disk);
    job.needs.mem = job.needs.mem.max(floor.mem).max(job.peak.unwrap_or(0));
    let class = job.class;
    let claim = tx.admit(sample(work, &policy, console)?, slot, job, None)?;
    if binding.is_some() {
        // A leased command has no new queue connection. Consume its signed
        // run ID once, even if the supervisor dies before writing a receipt.
        ensure!(config::valid_name(launch.id) && launch.id.len() <= 64, "invalid signed run ID");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(tx.dir.join(format!("accepted-{}", launch.id)))
            .context("cannot consume signed run ID")?;
    }
    tx.book.active.insert(slot, (class, claim));
    tx.save()?;
    Ok(Some(LeaseUse { work, slot, idle }))
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Control {
    /// Finish registered tickets and leases, refusing new tickets
    Drain,
    /// Show the admission state and any outstanding work
    Status,
    /// Accept new tickets again
    Resume,
    /// Refuse queued and new loans and reclaim lent VMs after the grace period
    PauseLending,
    /// Allow loans again under the existing owner policy, preserving any drain
    ResumeLending,
}

impl Transaction {
    fn draining(&self) -> Result<bool> {
        match fs::symlink_metadata(self.dir.join("worker-draining")) {
            Ok(m) => {
                ensure!(m.is_dir(), "unexpected worker drain marker");
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn apply_control(&self, policy: &Policy, action: Control) -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let (name, set, present) = match action {
            Control::Status => return Ok(()),
            Control::Drain | Control::Resume => ("worker-draining", matches!(action, Control::Drain), self.draining()?),
            Control::PauseLending | Control::ResumeLending => {
                ensure!(policy.lend.is_some(), "lending is not configured on this worker");
                (lending::PAUSED, matches!(action, Control::PauseLending), policy.paused(&self.dir)?)
            }
        };
        if set != present {
            let marker = self.dir.join(name);
            if set {
                fs::DirBuilder::new().mode(0o700).create(marker)?;
            } else {
                fs::remove_dir(marker)?;
            }
        }
        Ok(())
    }

    fn snapshot(
        &self,
        roster_revision: Option<String>,
        owner_wait: Option<&str>,
        policy: &Policy,
    ) -> Result<super::Summary> {
        let mut offered: Vec<_> = self.book.waiting.iter().filter_map(|p| p.offer.as_ref().map(|v| v.0)).collect();
        offered.sort_unstable();
        Ok(super::Summary {
            minimum_runtime: policy.minimum_runtime,
            yield_seconds: policy.lend.map(|p| p.grace().as_secs()),
            owner_wait: if policy.paused(&self.dir)? {
                Some(lending::REASON.to_owned())
            } else {
                owner_wait.map(str::to_owned)
            },
            draining: self.draining()?,
            roster_revision,
            waiting: self.book.waiting.len() - offered.len(),
            offered,
        })
    }
}

/// Local operator only. Registration checks the marker under this same
/// lock. A separate marker survives a queue rewrite or supervisor exit.
pub fn control(work: &Path, action: Control, quiet: impl Fn(u32) -> Result<()>) -> Result<serde_json::Value> {
    use std::os::unix::fs::DirBuilderExt;
    ensure!(work.is_absolute(), "absolute worker directory required");
    ensure!(
        !crate::identity::agent::present() && std::env::var_os("XT_DIRECT_CALLER").is_none(),
        "manage the worker locally without agent credentials"
    );
    let policy = Policy::read(work)?;
    let owner_wait = policy.owner_wait();
    let run = work.join("run");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&run)?;
    ensure!(run.symlink_metadata()?.is_dir(), "invalid worker run directory");
    let tx = Transaction::begin(work)?;
    tx.apply_control(&policy, action)?;
    let paused = policy.paused(&tx.dir)?;
    let summary = tx.snapshot(None, owner_wait, &policy)?;
    // A crashed supervisor may have left a stale claim, or a live process
    // group without a lock. Also inspect slots outside a reduced capacity.
    let mut slots: BTreeSet<_> = tx.book.active.keys().copied().collect();
    for entry in fs::read_dir(&run)? {
        let path = entry?.path();
        if matches!(path.extension().and_then(|ext| ext.to_str()), Some("lock" | "pgid" | "cgroup"))
            && let Some(n) = path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok())
        {
            slots.insert(n);
        }
    }
    let mut occupied = Vec::new();
    let mut unresolved = Vec::new();
    for n in slots {
        if summary.offered.contains(&n) {
            continue;
        }
        let file = open(&run.join(format!("{n}.lock")))?;
        if busy(&file)? {
            occupied.push(n);
        } else if quiet(n).is_err() {
            unresolved.push(n);
        }
    }
    Ok(serde_json::json!({
        "minimum_runtime":summary.minimum_runtime,"owner_wait":summary.owner_wait,"draining":summary.draining, "waiting":summary.waiting, "offered":summary.offered,
        "occupied":occupied, "unresolved":unresolved,
        "lending":policy.lend.map(|l| serde_json::json!({"paused":paused, "yield_seconds":l.grace().as_secs(), "cpu":l.cpu,"mem":l.mem,"cache_disk":l.cache_disk})),
        "drained":summary.draining && tx.book.waiting.is_empty() && occupied.is_empty() && unresolved.is_empty()
    }))
}

pub fn summary(work: &Path) -> Result<Option<super::Summary>> {
    if !work.join("queue.toml").try_exists()? {
        return Ok(None);
    }
    let policy = Policy::read(work)?;
    let roster_revision = policy.authority()?.map(|a| a.revision()).transpose()?;
    let owner_wait = policy.owner_wait();
    Ok(Some(Transaction::begin(work)?.snapshot(roster_revision, owner_wait, &policy)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(turn: &str, agent: bool, received: u64) -> Place {
        Place {
            vm: None,
            request: Request {
                vm_image: None,
                version: 1,
                runtime: Runtime::Host,
                id: turn.into(),
                turn: turn.into(),
                workspace: "app".into(),
                cache_key: None,
                agent,
                class: Class::Pass,
                needs: Resources::default(),
                peak: None,
                slots: 1,
            },
            received,
            binding: None,
            offer: None,
        }
    }

    #[test]
    fn vm_offers_reserve_the_full_shape_and_cannot_be_swapped() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let work = tmp.path();
        fs::write(work.join("queue.toml"), "slots=2")?;
        let policy = Policy::read(work)?;
        let mut machine = sample(work, &policy, policy.console())?;
        machine.reading.cpus = 4;
        machine.reading.load_one = Some(0.);
        fs::create_dir_all(work.join("run"))?;
        machine.reading.free_memory_bytes = Some(768 << 20);
        machine.reading.total_memory_bytes = Some(4096 << 20);
        machine.reading.memory_pressure = None;
        machine.reading.free_disk_bytes = 1 << 30;
        machine.reading.total_disk_bytes = 2 << 30;
        let vm = crate::worker_vm::Offer {
            engine: "qemu-kvm".into(),
            id: format!("sha256:{}", "a".repeat(64)),
            cpus: 2,
            memory_mib: 512,
            disk_bytes: 1 << 20,
        };
        let turn = "ab".repeat(16);
        let mut one = place(&turn, false, 1);
        one.request.slots = 2;
        one.request.runtime = Runtime::Vm;
        one.request.vm_image = Some(vm.id.clone());
        one.vm = Some(vm.clone());
        let next = "bc".repeat(16);
        let mut two = place(&next, false, 2);
        two.request.slots = 2;
        two.request.runtime = Runtime::Vm;
        two.request.vm_image = Some(vm.id.clone());
        two.vm = Some(vm.clone());
        let mut host = place(&"cd".repeat(16), false, 3);
        host.request.slots = 2;
        let mut book = Book { waiting: vec![one, two, host], ..Default::default() };
        let (status, _) = book.schedule(work, &policy, machine, 4, &next)?;
        assert!(matches!(status, Status::Waiting { .. }), "{status:?}");
        assert_eq!(book.waiting[0].offer.as_ref().unwrap().1.resources, vm.resources());
        assert!(book.waiting[1].offer.is_none());
        assert!(book.waiting[2].offer.is_some());
        let guard = open(&owner(&work.join("run"), &turn))?;
        guard.try_lock()?;
        let mut tx = Transaction::begin(work)?;
        tx.book = book;
        tx.save()?;
        drop(tx);
        let mut altered = vm.clone();
        altered.memory_mib *= 2;
        let body = serde_json::to_vec(&serde_json::json!({"vm":altered}))?;
        let (launch, _) = Launch::command("run-vm", "app", 1, &turn, &body)?;
        assert!(claim(work, &launch, None).is_err());
        let err = claim(work, &launch, Some(&turn)).err().context("accepted changed VM offer")?;
        assert!(err.to_string().contains("offer changed"), "{err:#}");
        Ok(())
    }

    #[test]
    fn lending_pause_survives_restart_and_is_independent_of_drain() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let work = tmp.path();
        let run = work.join("run");
        fs::create_dir(&run)?;
        let policy = Policy::parse(
            r#"
slots=1
minimum_runtime="vm"
[trust]
state_dir="/unused"
target="pool"
[lend]
cpu=2
mem="4G"
cache_disk="16G"
idle_for="5m"
runtime="vm"
yield_after="1m"
"#,
        )?;
        let tx = Transaction::begin(work)?;
        for _ in 0..2 {
            tx.apply_control(&policy, Control::PauseLending)?;
        }
        assert!(policy.lend.unwrap().owner_needs_machine(work));
        let snapshot = tx.snapshot(None, Some("idle"), &policy)?;
        assert_eq!(snapshot.owner_wait.as_deref(), Some(lending::REASON));
        assert!(!snapshot.draining);
        drop(tx);

        let tx = Transaction::begin(work)?;
        tx.apply_control(&policy, Control::Resume)?;
        assert!(policy.paused(&run)?);
        tx.apply_control(&policy, Control::Drain)?;
        for _ in 0..2 {
            tx.apply_control(&policy, Control::ResumeLending)?;
        }
        let snapshot = tx.snapshot(None, Some("idle"), &policy)?;
        assert_eq!(snapshot.owner_wait.as_deref(), Some("idle"));
        assert!(snapshot.draining);
        assert!(!policy.paused(&run)?);
        let marker = run.join(lending::PAUSED);
        std::os::unix::fs::symlink(work, &marker)?;
        assert!(tx.apply_control(&policy, Control::ResumeLending).is_err());
        assert!(policy.paused(&run).is_err());
        assert!(policy.lend.unwrap().owner_needs_machine(work));
        assert!(marker.is_symlink());
        Ok(())
    }

    #[test]
    fn worker_queue_promotion_preserves_arrival_order_at_the_exact_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let policy = Policy {
            lend: None,
            minimum_runtime: Runtime::Host,
            wake: BTreeMap::new(),
            ssh_keys: vec![],
            trust: None,
            slots: Slots::Count(1),
            reserve: Resources::default(),
            idle_for: None,
            hours: None,
            on_battery: None,
            agent_max_wait: Some("10s".into()),
        };
        let start = 100;
        let run = |now| {
            let mut book = Book {
                waiting: vec![place("agent", true, start), place("human", false, start + 1)],
                ..Default::default()
            };
            let machine = sample(tmp.path(), &policy, policy.console()).unwrap();
            let (status, changed) = book.schedule(tmp.path(), &policy, machine, now, "agent").unwrap();
            assert!(changed);
            assert_eq!(book.waiting.iter().filter(|p| p.offer.is_some()).count(), 1);
            status
        };
        assert!(matches!(run(start + 9_999_999), Status::Waiting { .. }));
        assert_eq!(run(start + 10_000_000), Status::Ready { slot: 1 });
    }
}
