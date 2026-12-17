//! Local and SSH reservations. Queue.lock serializes grants, claims and release.
//! Idle SSH reservations also have a keeper on the host. Every scheduler
//! observes their deadlines, even if no daemon is running. Busy reservations
//! also hold the ordinary slot flock and use the normal run supervisor.
use anyhow::{Context, Result, bail, ensure};
pub(crate) mod editor;
mod holder;
pub(crate) use holder::Monitor;
mod watch;
use clap::Args;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    time::{Duration, Instant},
};
pub use watch::{Watch, watch};

use crate::identity::peer::direct::session as direct_session;
use crate::{
    admission::{Claim, Demand, Resources},
    classify::Class,
    cli::RunArgs,
    config::{Config, Target},
    duration,
    identity::agent::{self, Principal},
    kind::ssh::Remote,
    placement, route,
    run::{self, Turn, Waiting},
    signals::Signals,
    snapshot::{Repo, Snapshot, Source},
    state::{self, RunMeta, RunState, State, Ticket},
    time,
};

#[derive(Args)]
pub struct Create {
    #[command(flatten)]
    request: Request,
    /// Print the lease ID and keep renewing until interrupted, released or expired
    #[arg(long)]
    foreground: bool,
}

#[derive(Args)]
pub struct Request {
    /// Owned local or SSH target, or group
    #[arg(short, long, default_value = "auto")]
    target: String,
    #[arg(long)]
    need: Vec<String>,
    #[arg(long)]
    workspace: Option<String>,
    /// Keep the slot without sending a source tree
    #[arg(long)]
    no_source: bool,
    /// Hard lifetime from grant
    #[arg(long, default_value = "1h")]
    ttl: String,
    /// Maximum time between commands
    #[arg(long, default_value = "15m")]
    idle: String,
}

#[derive(Args, Default)]
pub struct Exec {
    #[command(flatten)]
    results: crate::results::Options,
    lease: String,
    /// Give the command a terminal
    #[arg(long)]
    tty: bool,
    /// Reset the SSH checkout to the current local tree. Local edits are always visible on local slots
    #[arg(long)]
    sync: bool,
    #[arg(long)]
    fetch: Vec<String>,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    env: Vec<String>,
    /// Supply a named keychain secret to this command
    #[arg(long = "secret", value_name = "NAME")]
    secrets: Vec<String>,
    #[arg(long)]
    timeout: Option<String>,
    #[arg(short, long)]
    quiet: bool,
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Acquiring,
    Ready,
    Busy,
    Releasing,
    Unresolved,
    Released,
    Expired,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum HolderMode {
    Foreground,
    Watch,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Lease {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holder: Option<HolderMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<Principal>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<Forward>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub share: Vec<String>,
    #[serde(default)]
    last_run: Option<String>,
    pub id: String,
    pub target: String,
    pub slot: u32,
    pub cwd: PathBuf,
    pub workspace: String,
    #[serde(default)]
    pub no_source: bool,
    need: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    toolchains: Vec<crate::software::managed::Offer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<Ssh>,
    pub claim: Option<Claim>,
    pub granted_us: u64,
    pub expires_us: u64,
    pub idle_us: u64,
    ready_us: u64,
    state: Phase,
    pub run: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Ssh {
    destination: String,
    pub helper: String,
    pub snapshot: Option<Snapshot>,
    pub head: Option<String>,
    pub rel: String,
    delivery: Delivery,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Delivery {
    Fresh,
    Pending,
    Installed,
}

impl Ssh {
    pub fn verify(&self, t: &Target) -> Result<()> {
        ensure!(
            t.owned_worker() && t.is_own() && self.destination == state::ssh::destination(t)?,
            "SSH lease destination changed"
        );
        Ok(())
    }
    pub fn reuse(&self) -> bool {
        self.delivery == Delivery::Installed
    }

    fn snapshot(t: &Target, state: &State, r: &Repo) -> Result<Snapshot> {
        let mut options = run::snapshot_options(t, state)?;
        options.refuse_secrets = true;
        let snapshot = r.snapshot(Source::WorkingTree { untracked: true }, &options)?;
        ensure!(
            !snapshot.dirty || t.tree != Some(crate::config::TreePolicy::Committed),
            "SSH target takes committed work only"
        );
        Ok(snapshot)
    }
}

pub fn is_id(s: &str) -> bool {
    s.strip_prefix("l-").is_some_and(|id| id.len() == 22 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'))
}

fn path(state: &State, id: &str) -> Result<PathBuf> {
    ensure!(is_id(id), "invalid lease id");
    Ok(state.root.join("leases").join(format!("{id}.json")))
}

impl Lease {
    pub fn foreground(&self) -> bool {
        self.holder.is_some()
    }

    // All writers hold queue.lock. A final record moves out of the active
    // directory so the hot path scales with reservations still outstanding.
    fn save(&self, state: &State) -> Result<()> {
        let p = path(state, &self.id)?;
        let archive = p.with_extension("closed");
        if archive.try_exists()? {
            ensure!(!self.active(), "lease {} is final", self.id);
            return Ok(());
        }
        state::write_atomic(&p, &serde_json::to_vec(self)?)?;
        if !self.active() {
            fs::rename(&p, archive)?;
        }
        Ok(())
    }

    fn transition(&mut self, next: Phase) -> Result<()> {
        use Phase::*;
        ensure!(
            matches!(
                (self.state, next),
                (Acquiring, Ready | Unresolved | Releasing)
                    | (Ready, Busy | Expired | Released | Releasing | Unresolved)
                    | (Busy, Ready | Releasing | Unresolved | Released | Expired)
                    | (Unresolved, Releasing | Released | Expired)
                    | (Releasing, Releasing | Unresolved | Released | Expired)
            ),
            "lease {}: illegal transition {:?} to {next:?}",
            self.id,
            self.state
        );
        self.state = next;
        Ok(())
    }

    pub fn summary(&self) -> serde_json::Value {
        let deadline = if self.state == Phase::Ready {
            self.expires_us.min(self.ready_us.saturating_add(self.idle_us))
        } else {
            self.expires_us
        };
        serde_json::json!({"id":self.id,"target":self.target,"slot":self.slot,"workspace":self.workspace,"no_source":self.no_source,
            "session":self.session,"principal":self.principal,"ports":self.ports,"holder":self.holder,"invited":self.share.len(),"run":self.run,"state":self.state,"deadline":deadline.div_ceil(1_000_000)})
    }

    fn active(&self) -> bool {
        !matches!(self.state, Phase::Released | Phase::Expired)
    }

    fn read(state: &State, id: &str) -> Result<Self> {
        let p = path(state, id)?;
        let data = match fs::read(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::read(p.with_extension("closed")).with_context(|| format!("unknown lease {id}"))?
            }
            other => other?,
        };
        let mut l: Self = serde_json::from_slice(&data)?;
        ensure!(l.id == id, "lease id mismatch");
        let now = time::now_us();
        if (l.state == Phase::Acquiring
            || (l.state == Phase::Ready && !l.no_source && l.ssh.as_ref().is_some_and(|s| s.snapshot.is_none())))
            && state.owner_gone(&id[2..])?
        {
            l.transition(Phase::Unresolved)?;
        }
        if let Some(run) = &l.run {
            let m = state.read_meta(run)?;
            ensure!(m.lease.as_deref() == Some(id), "lease run mismatch");
            if !m.is_live() {
                if let Some(ssh) = &mut l.ssh
                    && ssh.delivery == Delivery::Pending
                    && let Ok(bytes) = fs::read(state.run_dir(run).join("usage.json"))
                    && let Ok(receipt) = serde_json::from_slice::<serde_json::Value>(&bytes)
                    && receipt["run"] == run.as_str()
                    && receipt["lease"] == id
                    && let Some(snapshot) = &ssh.snapshot
                    && receipt["lease_tree"] == snapshot.commit
                {
                    ssh.delivery = Delivery::Installed;
                }
                l.run = None;
                l.ready_us = m.ended_us.unwrap_or(now);
                let next = if l.ssh.is_some()
                    && (l.session.is_some() || matches!(l.state, Phase::Unresolved | Phase::Releasing))
                {
                    Phase::Releasing
                } else if l.ready_us >= l.expires_us {
                    Phase::Expired
                } else if matches!(l.state, Phase::Releasing | Phase::Unresolved) || l.session.is_some() {
                    Phase::Released
                } else {
                    Phase::Ready
                };
                l.transition(next)?;
            } else if l.state != Phase::Unresolved && state.owner_gone(run)? {
                l.transition(Phase::Unresolved)?;
            }
        }
        if l.state == Phase::Ready
            && let Some(principal) = &l.principal
            && agent::live_grant(state, principal, &l.target)?.is_none()
        {
            l.transition(Phase::Unresolved)?;
        }
        if l.state == Phase::Ready && (now >= l.expires_us || now.saturating_sub(l.ready_us) >= l.idle_us) {
            l.transition(Phase::Expired)?;
        }
        if l.foreground() && l.state == Phase::Ready && holder::gone(state, id)? {
            l.transition(if l.ssh.is_some() { Phase::Unresolved } else { Phase::Expired })?;
        }
        Ok(l)
    }
}

fn all_leases(state: &State, history: bool) -> Result<Vec<Lease>> {
    let dir = state.root.join("leases");
    if !dir.try_exists()? {
        return Ok(vec![]);
    }
    let mut leases = Vec::new();
    for f in fs::read_dir(dir)? {
        let p = f?.path();
        if p.extension().is_some_and(|x| x == "json" || (history && x == "closed")) {
            leases.push(Lease::read(state, p.file_stem().and_then(|x| x.to_str()).context("invalid lease file")?)?);
        }
    }
    leases.sort_by_key(|l| l.id.clone());
    leases.dedup_by(|a, b| a.id == b.id);
    leases.sort_by_key(|l| l.granted_us);
    Ok(leases)
}

pub fn active(state: &State) -> Result<Vec<Lease>> {
    Ok(all_leases(state, false)?.into_iter().filter(Lease::active).collect())
}

fn micros(value: &str) -> Result<u64> {
    let secs = duration::parse(value)?;
    ensure!(secs > 0, "lease durations must be positive");
    secs.checked_mul(1_000_000).context("duration too large")
}

pub fn create(cfg: &Config, state: &State, args: Create, sig: &Signals) -> Result<i32> {
    use std::io::Write;
    let mut holder = None;
    let mode = if args.foreground {
        Acquisition::Foreground(HolderMode::Foreground, &mut holder)
    } else {
        Acquisition::Standard
    };
    let Some(l) = acquire(cfg, state, args.request, sig, mode)? else { return Ok(run::CANCELLED) };
    if !args.foreground {
        println!("{}", l.id);
        return Ok(0);
    }
    let result = (|| -> Result<i32> {
        let grant = agent::current(state)?;
        agent::watch(state, grant.as_ref());
        writeln!(std::io::stdout(), "{}", l.id)?;
        std::io::stdout().flush()?;
        loop {
            if sig.stop().is_some() {
                return Ok(run::CANCELLED);
            }
            match Lease::read(state, &l.id)?.state {
                Phase::Ready | Phase::Busy => std::thread::sleep(Duration::from_millis(150)),
                Phase::Releasing | Phase::Released | Phase::Expired => return Ok(0),
                _ => bail!("lost foreground lease {}", l.id),
            }
        }
    })();
    release(cfg, state, &l.id)?;
    result
}

struct SessionOptions {
    name: String,
    ports: Vec<Forward>,
    share: Vec<String>,
}

enum Acquisition<'a> {
    Standard,
    Foreground(HolderMode, &'a mut Option<holder::Holder>),
    Session(SessionOptions),
    Editor(&'a mut Option<state::Lock>),
}

fn acquire(
    cfg: &Config,
    state: &State,
    args: Request,
    sig: &Signals,
    options: Acquisition<'_>,
) -> Result<Option<Lease>> {
    let mut holder = None;
    let (session, ports, share, owner) = match options {
        Acquisition::Foreground(mode, guard) => {
            holder = Some((mode, guard));
            (None, vec![], vec![], None)
        }
        Acquisition::Session(s) => (Some(s.name), s.ports, s.share, None),
        Acquisition::Standard => (None, vec![], vec![], None),
        Acquisition::Editor(guard) => (None, vec![], vec![], Some(guard)),
    };
    let editor = owner.is_some();
    let grant = agent::current(state)?;
    let ttl = micros(&args.ttl)?;
    let idle_us = micros(&args.idle)?;
    let cwd = std::env::current_dir()?;
    let repo = if editor || args.no_source { None } else { crate::snapshot::find_repo(&cwd, None)? };
    let workspace = run::sanitize(&args.workspace.unwrap_or_else(|| {
        if args.no_source {
            return "machine".into();
        }
        repo.as_ref()
            .map(|r| r.name())
            .unwrap_or_else(|| cwd.file_name().unwrap_or_default().to_string_lossy().into_owned())
    }));
    let mut eligible = Vec::new();
    let mut probes = Vec::new();
    for name in cfg.resolve(&args.target)? {
        let target = cfg.target(&name)?;
        let caps = target.connector().capabilities(target);
        let supported = if editor {
            caps.has("ssh_endpoint") && name == args.target
        } else if args.no_source {
            caps.has("no_source")
        } else {
            target.in_place() || (target.uses_worker() && repo.is_some())
        };
        if supported
            && caps.profile.trust == "own"
            && target.is_own()
            && grant.as_ref().is_none_or(|g| g.allows(&name) && target.env.keys().all(|k| g.secret_allowed(k)))
            && crate::secrets::policy(target, &[], grant.as_ref(), session.is_some()).is_ok()
            && caps.has("multi_exec")
            && (ports.is_empty() || caps.has("ports"))
            && (share.is_empty()
                || (caps.has("shared_sessions")
                    && target.worker_device.as_ref().is_some_and(|key| !share.contains(key))))
            && (session.is_none() || caps.has("sessions"))
            && let Ok(labels) = caps.match_needs(&args.need, &target.all_tags())
        {
            probes.push(labels);
            eligible.push(name);
        }
    }
    ensure!(share.is_empty() || !eligible.is_empty(), "sharing requires an eligible shared_sessions worker");
    ensure!(ports.is_empty() || !eligible.is_empty(), "port forwarding requires an eligible worker session target");
    ensure!(
        !eligible.is_empty(),
        "no eligible multi_exec target in {}{}",
        args.target,
        if args.no_source || repo.is_some() || editor {
            ""
        } else {
            " (a worker requires a Git repository or Jujutsu workspace by default. Use --no-source to skip transfer)"
        }
    );
    let mut demand = Demand::new(Class::Pass, Resources::parse(&args.need)?, &workspace, "xt lease", "");
    demand.selectors = args.need.clone();
    if !editor {
        let selection = crate::software::Selection::new(&args.need, &[])?;
        let tools = if args.no_source {
            selection.without_source()?
        } else {
            selection.local(repo.as_ref().map_or(cwd.as_path(), |r| &r.root))?
        };
        for (name, labels) in eligible.iter().zip(probes) {
            let target = cfg.target(name)?;
            demand.require_tools(name, tools.clone(), labels, target.in_place(), None)?;
        }
    }
    crate::software::managed::local(cfg, state, &mut demand, None);
    if let Some(g) = &grant {
        g.stamp(&mut demand);
    }
    fs::DirBuilder::new().mode(0o700).recursive(true).create(state.root.join("leases"))?;
    let (id, lock) = state.reserve_run()?;
    let mut owner_lock = Some(lock);
    // The proxy owns a temporary lease until its SSH stream closes. If
    // killed mid-stream, leave it recoverable by the normal queue scan.
    if let Some(guard) = owner {
        *guard = owner_lock.take();
    }
    let key = format!("l-{id}");
    state::request::link(&key)?;
    let mut meta = RunMeta {
        id: id.clone(),
        pid: std::process::id(),
        demand: demand.clone(),
        workspace: workspace.clone(),
        no_source: args.no_source,
        ..Default::default()
    };
    let ticket = Ticket {
        id,
        pid: meta.pid,
        key: key.clone(),
        demand,
        eligible,
        order_us: time::now_us(),
        workspace: workspace.clone(),
        recovering: Default::default(),
        refused: vec![],
        pay_after_us: None,
        timeout_secs: None,
    };
    let (target, slot, lock) =
        match run::wait_turn(cfg, state, ticket, &mut meta, sig, Waiting::Reserve { quiet: editor }, |_| None)? {
            Turn::Got(t, n, l) => (t, n, l),
            Turn::Cancelled => return Ok(None),
            Turn::Refused(e) => bail!("lease refused: {e}"),
            _ => bail!("lease acquisition interrupted"),
        };
    run::reap_previous(cfg, state, &target, slot, &lock, editor)?;
    let t = cfg.target(&target)?;
    let ssh = if t.uses_worker() {
        ensure!(editor || args.no_source || repo.is_some(), "no repository");
        Some(Ssh {
            destination: state::ssh::destination(t)?,
            snapshot: repo.as_ref().map(|r| Ssh::snapshot(t, state, r)).transpose()?,
            head: repo.as_ref().and_then(|r| r.head.clone()),
            rel: repo.as_ref().map(|r| r.rel.clone()).unwrap_or_default(),
            delivery: Delivery::Fresh,
            helper: Remote::prepare_lease(t, state, &workspace, args.no_source)?,
        })
    } else {
        None
    };
    let _q = state.queue_lock()?;
    if sig.stop().is_some() {
        return Ok(None);
    }
    let session = session.map(|s| if s.is_empty() { key.clone() } else { s });
    if session.is_some() {
        ensure!(!active(state)?.iter().any(|l| l.session == session), "session name in use");
    }
    let granted_us = time::now_us();
    ensure!(agent::current(state)? == grant, "lease grant changed");
    let mut expires_us = granted_us.checked_add(ttl).context("TTL too large")?;
    if let Some(g) = &grant {
        expires_us = expires_us.min(g.expires.saturating_mul(1_000_000));
        ensure!(expires_us > granted_us, "lease grant expired");
    }
    let lease = Lease {
        holder: holder.as_ref().map(|(mode, _)| *mode),
        principal: grant.as_ref().map(agent::Grant::principal),
        id: key,
        ssh,
        session,
        ports,
        share,
        last_run: None,
        target,
        slot,
        cwd,
        workspace,
        no_source: args.no_source,
        need: args.need,
        claim: meta.claim,
        toolchains: meta.toolchains,
        granted_us,
        expires_us,
        idle_us,
        ready_us: granted_us,
        state: if t.uses_worker() { Phase::Acquiring } else { Phase::Ready },
        run: None,
    };
    let mut reserve = || -> Result<()> {
        if let Some((_, guard)) = &mut holder {
            **guard = Some(holder::Holder::start(t, state, &lease, owner_lock.take().context("missing lease owner")?)?);
        } else if lease.ssh.is_some() {
            Remote::reservation(t, state, &lease, false)?;
        }
        Ok(())
    };
    if lease.ssh.is_none() {
        reserve()?;
    }
    lease.save(state)?;
    drop(_q);
    if lease.ssh.is_some() {
        placement::invalidate(state, &lease.target);
        let grant = reserve().and_then(|_| {
            let _q = state.queue_lock()?;
            let mut l = Lease::read(state, &lease.id)?;
            ensure!(
                l.state == Phase::Acquiring && sig.stop().is_none() && time::now_us() < l.expires_us,
                "lease acquisition interrupted"
            );
            ensure!(agent::current(state)? == grant, "lease grant changed");
            l.ready_us = time::now_us();
            l.transition(Phase::Ready)?;
            l.save(state)?;
            Ok(l)
        });
        return match grant {
            Ok(l) => Ok(Some(l)),
            Err(e) => {
                release(cfg, state, &lease.id).with_context(|| format!("{}: {e:#}, cleanup pending", lease.id))?;
                Err(e)
            }
        };
    }
    Ok(Some(lease))
}

pub fn claim(cfg: &Config, state: &State, l: &Lease, mut ticket: Ticket, meta: &mut RunMeta) -> Result<Turn> {
    if l.principal.is_some() && l.session.is_none() {
        agent::sign_request(state, &ticket)?;
    }
    if l.session.is_some() && l.principal.is_some() && cfg.target(&l.target)?.kind == crate::config::Kind::Xtd {
        direct_session::begin(l, &ticket.id)?;
    }
    if l.ssh.is_some() {
        placement::refresh(cfg, state, &ticket)?;
    }
    let console = crate::availability::Console::local(cfg);
    let _q = state.queue_lock()?;
    let mut current = Lease::read(state, &l.id)?;
    let grant = agent::current(state)?;
    ensure!(
        current.principal == ticket.demand.principal
            && current.principal == grant.as_ref().map(agent::Grant::principal),
        "lease belongs to another principal"
    );
    if let Some(g) = &grant
        && current.session.is_none()
    {
        agent::verify_request(state, &ticket, g)?;
    }
    ensure!(current.state == Phase::Ready, "lease {} is {:?}", l.id, current.state);
    ensure!(
        current.target == l.target
            && current.no_source == l.no_source
            && current.slot == l.slot
            && current.expires_us == l.expires_us
            && current.last_run == l.last_run,
        "lease changed"
    );
    let t = cfg.target(&l.target)?;
    ensure!(t.is_own() && l.slot <= t.capacity(), "leased target changed");
    if let Some(ssh) = &l.ssh {
        ssh.verify(t)?;
    } else {
        ensure!(t.in_place(), "leased target changed");
    }
    let lock = state.try_slot(&l.target, l.slot)?.context("leased slot is occupied")?;
    let mut views = run::views(cfg, state)?;
    views.retain(|v| v.name == l.target);
    let view = views.first_mut().context("missing lease target")?;
    ensure!(!view.policy.held, "leased target is on hold");
    view.policy.free = [l.slot].into();
    view.room = 1;
    placement::apply(console, cfg, state, &state.runs()?, std::slice::from_mut(&mut ticket), &mut views, Some(&l.id))?;
    let waiter = route::Waiter {
        id: ticket.id.clone(),
        eligible: ticket.eligible.clone(),
        demand: ticket.demand.clone(),
        workspace: ticket.workspace.clone(),
        order_us: ticket.order_us,
        move_after_us: None,
        pay_after_us: None,
        timeout_secs: ticket.timeout_secs,
    };
    let mut given = route::allocate(&views, &[waiter], time::now_us());
    let mut decision = given.remove(&ticket.id).context("missing lease decision")?;
    // A fresh inventory may advertise another package with the same
    // version but different bytes or probe policy. Never substitute it.
    if decision.target.is_some() && !current.toolchains.iter().all(|p| decision.toolchains.contains(p)) {
        decision = route::Decision::default();
        decision.reasons.insert(l.target.clone(), "leased tool package changed or no longer authorised".into());
        decision.impossible.insert(l.target.clone());
    }
    placement::record(state, &ticket, &views, &decision, decision.slot)?;
    ensure!(
        decision.target.as_ref() == Some(&l.target) && decision.slot == Some(l.slot),
        "lease cannot run now: {}",
        decision.reasons.values().cloned().collect::<Vec<_>>().join(", ")
    );
    let now = time::now_us();
    ensure!(now < l.expires_us && now.saturating_sub(current.ready_us) < l.idle_us, "lease expired");
    if let Some(ssh) = &l.ssh {
        state::ssh::Execution::prepare(state, &meta.id, t, ssh.helper.clone())?;
        let mut next = ssh.clone();
        if !l.no_source && !next.reuse() {
            next.delivery = Delivery::Pending;
        }
        current.ssh = Some(next);
    } else {
        state::local::intend(state, &meta.id)?;
    }
    current.transition(Phase::Busy)?;
    current.run = Some(meta.id.clone());
    current.last_run = current.run.clone();
    current.save(state)?;
    state.transition(meta, RunState::Running, |m| {
        m.tree = l.ssh.as_ref().and_then(|s| s.snapshot.as_ref()).map(|s| s.commit.clone());
        m.started = Some(now / 1_000_000);
        m.started_us = Some(now);
        m.slot = Some(l.slot);
        m.target = Some(l.target.clone());
        m.execution = Some(state::Execution::for_target(t));
        m.claim = decision.claim;
        m.toolchains = decision.toolchains;
        Ok(())
    })?;
    Ok(Turn::Got(l.target.clone(), l.slot, lock))
}

pub fn execute(cfg: &Config, state: &State, args: Exec, sig: &Signals) -> Result<i32> {
    execute_as(cfg, state, args, sig, Invocation::Exec)
}

enum Invocation {
    Exec,
    Session,
    Watch,
}

fn execute_as(cfg: &Config, state: &State, args: Exec, sig: &Signals, invocation: Invocation) -> Result<i32> {
    let session = matches!(invocation, Invocation::Session);
    let mut lease = Lease::read(state, &args.lease)?;
    let grant = agent::current(state)?;
    ensure!(lease.principal == grant.as_ref().map(agent::Grant::principal), "lease belongs to another principal");
    ensure!(!lease.no_source || !args.sync, "--sync cannot change a --no-source lease");
    ensure!(
        lease.ssh.as_ref().is_none_or(|s| s.snapshot.is_some() != lease.no_source),
        "reserved for an SSH connection"
    );
    ensure!(lease.session.is_some() == session, "use xt attach for a session");
    ensure!(
        (lease.holder == Some(HolderMode::Watch)) == matches!(invocation, Invocation::Watch),
        "lease reserved for xt watch"
    );
    let t = cfg.target(&lease.target)?;
    ensure!(!session || t.connector().capabilities(t).has("sessions"), "sessions disabled on target");
    ensure!(lease.state == Phase::Ready, "lease {} is {:?}", lease.id, lease.state);
    if let Some(ssh) = &mut lease.ssh {
        ssh.verify(t)?;
        if args.tty {
            ensure!(args.env.is_empty(), "explicit env forwarding is unavailable for SSH terminals");
            ensure!(
                !t.env.keys().any(|key| run::terminal_secret(key)),
                "SSH terminals cannot carry configured credentials"
            );
        }
        ensure!(!args.tty || t.connector().capabilities(t).has("tty"), "target does not provide tty");
        if args.sync {
            let repo = crate::snapshot::find_repo(&lease.cwd, None)?.context("no repository")?;
            ssh.snapshot = Some(Ssh::snapshot(t, state, &repo)?);
            ssh.head = repo.head;
            ssh.delivery = Delivery::Fresh;
        }
        ensure!(ssh.delivery != Delivery::Pending, "checkout not confirmed, use --sync");
    } else {
        ensure!(t.in_place(), "leased target changed");
    }
    let run_args = RunArgs {
        results: args.results,
        target: lease.target.clone(),
        tty: args.tty,
        need: lease.need.clone(),
        workspace: Some(lease.workspace.clone()),
        no_source: lease.no_source,
        command: args.command,
        timeout: args.timeout,
        fetch: args.fetch,
        out: args.out,
        env: args.env,
        secrets: args.secrets,
        quiet: args.quiet,
        ..Default::default()
    };
    let result = run::execute(cfg, state, run_args, sig, Some(&lease));
    if session && lease.ssh.is_some() {
        // A failed setup may never reach the terminal worker. Confirm
        // retirement even when the worker normally retires itself.
        release(cfg, state, &lease.id)?;
    } else {
        let _q = state.queue_lock()?;
        Lease::read(state, &lease.id)?.save(state)?;
    }
    result
}

pub fn list(state: &State, all: bool, json: bool, sessions: bool) -> Result<i32> {
    let mut leases = all_leases(state, all)?;
    if let Some(g) = agent::current(state)? {
        leases.retain(|l| l.principal.as_ref() == Some(&g.principal()));
    }
    if sessions {
        leases.retain(|l| l.session.is_some());
    }
    if !all {
        leases.retain(Lease::active);
    }
    if json {
        let key = if sessions { "sessions" } else { "leases" };
        println!("{}", serde_json::json!({"version":1,(key):leases}));
    } else {
        for l in leases {
            println!(
                "{}  {} slot {}  {:?}  {}  {}",
                l.id,
                l.target,
                l.slot,
                l.state,
                l.run.as_deref().unwrap_or(""),
                match l.holder {
                    Some(HolderMode::Watch) => "watch",
                    Some(HolderMode::Foreground) => "foreground",
                    None => l.session.as_deref().unwrap_or(""),
                }
            );
        }
    }
    Ok(0)
}

/// Recover the original local process or verify the pinned SSH destination
/// before contacting a connector selected by a later configuration.
pub fn recover(cfg: &Config, state: &State, m: &RunMeta) -> Result<()> {
    let id = m.lease.as_deref().context("run has no lease")?;
    {
        let _q = state.queue_lock()?;
        let mut lease = Lease::read(state, id)?;
        if !state.read_meta(&m.id)?.is_live() {
            lease.save(state)?;
            return Ok(());
        }
        ensure!(state.owner_gone(&m.id)?, "lease still has a live owner");
        if lease.run.as_ref() == Some(&m.id) {
            lease.transition(Phase::Releasing)?;
            lease.save(state)?;
        } else {
            ensure!(m.state == RunState::Queued, "run does not belong to this lease");
            return state.transition(&mut m.clone(), RunState::Cancelled, |_| Ok(()));
        }
    }
    let l = Lease::read(state, id)?;
    if let Some(ssh) = &l.ssh {
        ssh.verify(cfg.target(&l.target)?)?;
        if let Err(e) = crate::reap::reap(cfg, state, m)
            && state.read_meta(&m.id)?.is_live()
        {
            return Err(e);
        }
        return release(cfg, state, id).map(|_| ());
    }
    let result = state.transition(&mut m.clone(), RunState::Cancelled, |m| {
        if m.state == RunState::Running {
            state::local::reconcile(state, &m.id)?;
        }
        Ok(())
    });
    if let Err(e) = result
        && state.read_meta(&m.id)?.is_live()
    {
        return Err(e);
    }
    if let Ok(socket) = crate::terminal::socket(state, &m.id) {
        let _ = fs::remove_file(socket);
    }
    let _q = state.queue_lock()?;
    Lease::read(state, id)?.save(state)?;
    Ok(())
}

/// A reservation can be left uncertain before the first command, or
/// after the final command has an exit. Neither case has a live run to scan.
pub fn reconcile_pending(cfg: &Config, state: &State, only: Option<&str>) -> Result<bool> {
    let leases = match only {
        Some(id) => vec![Lease::read(state, id)?],
        None => active(state)?,
    };
    let mut pending = false;
    for l in leases {
        if !matches!(l.state, Phase::Releasing | Phase::Unresolved) {
            continue;
        }
        let result = match &l.run {
            Some(run) if only.is_some() && state.owner_gone(run)? => recover(cfg, state, &state.read_meta(run)?),
            Some(_) => continue,
            None => release(cfg, state, &l.id).map(|_| ()),
        };
        match result {
            Ok(()) => println!("lease {} reconciled", l.id),
            Err(e) => {
                pending = true;
                eprintln!("xt: lease {} still pending: {e:#}", l.id);
            }
        }
    }
    Ok(pending)
}

/// The roster has already been committed and its lock released. Active
/// commands watch it themselves. Idle reservations have no client to wake.
pub fn retire_revoked(state: &State) {
    let retire = || -> Result<()> {
        for l in active(state)? {
            if l.state == Phase::Unresolved
                && l.run.is_none()
                && let Some(p) = &l.principal
                && agent::live_grant(state, p, &l.target)?.is_none()
                && let Err(e) = Config::load().and_then(|cfg| release(&cfg, state, &l.id))
            {
                eprintln!("xt: lease {} cleanup pending, retry xt reconcile: {e:#}", l.id);
            }
        }
        Ok(())
    };
    if let Err(e) = retire() {
        eprintln!("xt: roster updated, check outstanding leases with xt reconcile: {e:#}");
    }
}

pub fn needs_recovery(state: &State, target: &str) -> Result<bool> {
    Ok(active(state)?.iter().any(|l| l.target == target && l.state == Phase::Unresolved))
}

pub fn recover_waiting(cfg: &Config, state: &State, ticket: &Ticket) -> Result<()> {
    for l in all_leases(state, false)? {
        if !l.active() {
            let _q = state.queue_lock()?;
            Lease::read(state, &l.id)?.save(state)?;
        } else if ticket.eligible.contains(&l.target) && matches!(l.state, Phase::Releasing | Phase::Unresolved) {
            if let Some(id) = l.run {
                if state.owner_gone(&id)? {
                    recover(cfg, state, &state.read_meta(&id)?)?;
                }
            } else {
                release(cfg, state, &l.id)?;
            }
        }
    }
    Ok(())
}

pub fn release_owned(cfg: &Config, state: &State, id: &str) -> Result<i32> {
    if let Some(g) = agent::current(state)? {
        let l = Lease::read(state, id)?;
        ensure!(l.principal == Some(g.principal()) && g.allows(&l.target), "lease belongs to another principal");
    }
    release(cfg, state, id)
}

fn release(cfg: &Config, state: &State, id: &str) -> Result<i32> {
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        let q = state.queue_lock()?;
        let mut lease = Lease::read(state, id)?;
        let Some(run) = lease.run.clone() else {
            if lease.active() && lease.ssh.is_some() {
                lease.transition(Phase::Releasing)?;
                lease.save(state)?;
                drop(q);
                let result = cfg.target(&lease.target).and_then(|t| Remote::reservation(t, state, &lease, true));
                placement::invalidate(state, &lease.target);
                let _q = state.queue_lock()?;
                let mut current = Lease::read(state, id)?;
                if !current.active() {
                    return Ok(0);
                }
                if let Err(e) = result {
                    if current.state != Phase::Unresolved {
                        current.transition(Phase::Unresolved)?;
                    }
                    current.save(state)?;
                    return Err(e.context(format!("SSH lease {id} release unresolved, retry xt release {id}")));
                }
                current.transition(Phase::Released)?;
                current.save(state)?;
                return Ok(0);
            }
            if lease.active() {
                lease.transition(Phase::Released)?;
            }
            lease.save(state)?;
            return Ok(0);
        };
        lease.transition(Phase::Releasing)?;
        lease.save(state)?;
        let m = state.read_meta(&run)?;
        drop(q);
        if m.is_live() {
            if state.owner_gone(&run)? {
                recover(cfg, state, &m)?;
            } else {
                state.signal_owner(&m, libc::SIGTERM);
            }
        }
        ensure!(Instant::now() < end, "lease cleanup pending for {run}");
        std::thread::sleep(Duration::from_millis(80));
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Forward {
    pub local: u16,
    pub remote: u16,
}

impl std::str::FromStr for Forward {
    type Err = anyhow::Error;
    fn from_str(spec: &str) -> Result<Self> {
        let (local, remote) = spec.split_once(':').unwrap_or((spec, spec));
        let parse = |s: &str| s.parse::<u16>().ok().filter(|&p| p > 0).context("expected a port between 1 and 65535");
        Ok(Self { local: parse(local)?, remote: parse(remote)? })
    }
}

#[derive(Args)]
pub struct Session {
    /// Allow a paired device to read and type in this direct worker session. Repeat for more devices
    #[arg(long, value_name = "DEVICE_PUBLIC_KEY")]
    share: Vec<String>,
    /// Forward a loopback TCP port for this worker session. Repeat for more ports
    #[arg(long = "port", value_name = "LOCAL[:REMOTE]")]
    ports: Vec<Forward>,
    #[arg(short, long, default_value = "auto")]
    target: String,
    #[arg(long)]
    need: Vec<String>,
    #[arg(long)]
    workspace: Option<String>,
    /// Keep the slot without sending a source tree
    #[arg(long)]
    no_source: bool,
    #[arg(long, default_value = "8h")]
    ttl: String,
    #[arg(long)]
    name: Option<String>,
    /// Print the lease ID and leave the terminal running
    #[arg(long)]
    detach: bool,
    #[arg(last = true)]
    program: Vec<String>,
}

fn session_message_ready(child: &std::process::Child) -> Result<bool> {
    use std::os::fd::AsRawFd;
    let stdout = child.stdout.as_ref().context("missing terminal signing pipe")?;
    let mut fd = libc::pollfd { fd: stdout.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: the live child pipe is borrowed throughout this poll.
    Ok(unsafe { libc::poll(&mut fd, 1, 0) } > 0 && fd.revents & libc::POLLIN != 0)
}

pub fn session(cfg: &Config, state: &State, args: Session, sig: &Signals) -> Result<i32> {
    use std::process::{Command, Stdio};
    agent::current(state)?;
    direct_session::validate_shares(state, &args.share)?;
    let mut program = args.program;
    let mut local_ports = std::collections::BTreeSet::new();
    for mapping in &args.ports {
        ensure!(local_ports.insert(mapping.local), "duplicate local port {}", mapping.local);
    }

    if let Some(name) = &args.name {
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && !is_id(name)
                && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "invalid session name"
        );
        ensure!(!active(state)?.iter().any(|l| l.session.as_ref() == Some(name)), "session name in use");
    }
    let req = Request {
        no_source: args.no_source,
        target: args.target,
        need: args.need,
        workspace: args.workspace,
        ttl: args.ttl,
        idle: "1m".into(),
    };
    let options = SessionOptions { name: args.name.unwrap_or_default(), ports: args.ports, share: args.share };
    let Some(l) = acquire(cfg, state, req, sig, Acquisition::Session(options))? else {
        return Ok(run::CANCELLED);
    };
    if program.is_empty() {
        program = if l.ssh.is_some() {
            vec![r#"exec "${SHELL:-/bin/sh}" -i"#.into()]
        } else {
            vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()), "-i".into()]
        };
    }
    let start = || -> Result<String> {
        let signature = agent::authorize_session(state, &l, &program)?;
        let target = cfg.target(&l.target)?;
        let mut countersign = signature.is_some() && target.worker_device.is_some();
        let mut delegate = countersign && target.kind == crate::config::Kind::Xtd;
        let mut cmd = Command::new(crate::gate::executable()?);
        agent::filter_env(state, &mut cmd)?;
        cmd.args(["__session", &l.id, "--"])
            .args(&program)
            .env("XT_STATE_DIR", state.root.canonicalize()?)
            .env("XT_CONFIG", cfg.path.canonicalize()?)
            .stdin(if signature.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(if countersign { Stdio::piped() } else { Stdio::null() })
            .stderr(Stdio::null());
        crate::gate::detach(&mut cmd)?;
        let mut child = cmd.spawn()?;
        if let Some(signature) = signature {
            use std::io::Write;
            child.stdin.as_mut().context("missing session authorisation pipe")?.write_all(signature.as_bytes())?;
            if !countersign {
                drop(child.stdin.take());
            }
        }
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            if delegate && session_message_ready(&child)? {
                direct_session::approve(state, target, &l, &mut child, &program)?;
                delegate = false;
            }
            let lease = Lease::read(state, &l.id)?;
            if let Some(run) = lease.last_run {
                let m = state.read_meta(&run)?;
                if !m.is_live() {
                    ensure!(m.state != RunState::Failed, "session startup failed, see xt logs {run}");
                    return Ok(run);
                }
                if countersign && !delegate && session_message_ready(&child)? {
                    use std::io::{Read, Write};
                    let stdout = child.stdout.as_mut().context("missing terminal signing pipe")?;
                    let mut hash = [0u8; 64];
                    stdout.read_exact(&mut hash)?;
                    ensure!(
                        m.pid == child.id()
                            && m.lease.as_ref() == Some(&l.id)
                            && m.demand.principal == l.principal
                            && m.command == crate::command::shell_line(&program),
                        "session launch changed"
                    );
                    let signature = crate::identity::worker::approve_terminal(
                        state,
                        target,
                        &l,
                        &run,
                        std::str::from_utf8(&hash)?,
                    )?;
                    child.stdin.take().context("missing terminal signing pipe")?.write_all(signature.as_bytes())?;
                    countersign = false;
                }
                if l.ssh.is_some() && state.run_dir(&run).join("remote-ready").try_exists()? {
                    return Ok(run);
                }
                if l.ssh.is_none()
                    && matches!(state::local::load(&state.run_dir(&run)), Ok(state::local::Process::Active { .. }))
                    && crate::terminal::socket(state, &run)?.try_exists()?
                {
                    return Ok(run);
                }
            }
            if let Some(status) = child.try_wait()? {
                if let Some(run) = Lease::read(state, &l.id)?.last_run
                    && state.read_meta(&run)?.state == RunState::Done
                {
                    return Ok(run);
                }
                bail!("session startup failed ({status})");
            }
            ensure!(Instant::now() < end && sig.stop().is_none(), "session startup interrupted");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let run = match start() {
        Ok(id) => id,
        Err(e) => {
            release(cfg, state, &l.id)?;
            return Err(e);
        }
    };
    if args.detach {
        println!("{}", l.id);
        return Ok(0);
    }
    let grant = agent::current(state)?;
    agent::watch(state, grant.as_ref());
    eprintln!("xt: session {} (Ctrl-] to detach)", l.id);
    connect(cfg, state, &l, &run, sig, true)
}

pub fn serve(cfg: &Config, state: &State, lease: String, command: Vec<String>, sig: &Signals) -> Result<i32> {
    let l = Lease::read(state, &lease)?;
    ensure!(l.session.is_some(), "not a session");
    agent::accept_session(state, &l, &command, cfg.target(&l.target)?.worker_device.is_some())?;
    let args = Exec { lease, command, tty: true, quiet: true, ..Default::default() };
    execute_as(cfg, state, args, sig, Invocation::Session)
}

fn shared_command(cfg: &Config, state: &State, name: &str, id: Option<&str>) -> Result<std::process::Command> {
    let grant = agent::current(state)?;
    ensure!(grant.as_ref().is_none_or(|g| g.allows(name)), "worker outside agent grant");
    agent::watch(state, grant.as_ref());
    let target = cfg.target(name)?;
    ensure!(target.connector().capabilities(target).has("shared_sessions"), "worker session sharing unavailable");
    Remote::shared_session(target, state, id)
}

pub fn attach_worker(cfg: &Config, state: &State, name: &str, id: &str, sig: &Signals) -> Result<i32> {
    ensure!(is_id(id), "use a lease ID from xt sessions -t {name}");
    crate::terminal::attach_worker(shared_command(cfg, state, name, Some(id))?, sig)
}

pub fn worker_sessions(cfg: &Config, state: &State, name: &str, json: bool) -> Result<i32> {
    #[derive(Deserialize, Serialize)]
    struct Active {
        id: String,
        run: String,
        slot: u32,
    }
    #[derive(Deserialize)]
    struct List {
        version: u32,
        sessions: Vec<Active>,
    }
    let mut cmd = shared_command(cfg, state, name, None)?;
    let out = crate::proc::output(&mut cmd, None, Some(Instant::now() + Duration::from_secs(20)), true)?;
    ensure!(out.status.success(), "cannot read worker sessions: {}", String::from_utf8_lossy(&out.stderr).trim());
    let list: List = serde_json::from_slice(&out.stdout)?;
    ensure!(
        list.version == 1
            && list.sessions.iter().all(|s| is_id(&s.id) && crate::config::valid_name(&s.run) && s.slot > 0),
        "invalid worker session list"
    );
    if json {
        println!("{}", serde_json::json!({"version":1,"target":name,"sessions":list.sessions}));
    } else {
        for row in list.sessions {
            println!("{}  {name} slot {}  {}", row.id, row.slot, row.run);
        }
    }
    Ok(0)
}

pub fn attach(cfg: &Config, state: &State, name: &str, sig: &Signals) -> Result<i32> {
    let grant = agent::current(state)?;
    agent::watch(state, grant.as_ref());
    let lease = active(state)?
        .into_iter()
        .filter(|l| grant.as_ref().is_none_or(|g| l.principal == Some(g.principal()) && g.allows(&l.target)))
        .find(|l| l.session.is_some() && (l.id == name || l.session.as_deref() == Some(name)))
        .context("no active session with that name or id")?;
    let run = lease.run.as_deref().context("session has no running terminal")?;
    connect(cfg, state, &lease, run, sig, false)
}

fn connect(cfg: &Config, state: &State, l: &Lease, run: &str, sig: &Signals, initial: bool) -> Result<i32> {
    let remote = keyboard(cfg, state, l, run, initial)?;
    crate::terminal::attach(state, run, sig, initial, remote)
}

fn keyboard(
    cfg: &Config,
    state: &State,
    l: &Lease,
    run: &str,
    initial: bool,
) -> Result<Option<crate::terminal::Keyboard>> {
    if l.ssh.is_none() {
        return Ok(None);
    }
    let target = cfg.target(&l.target)?;
    let sync = !initial
        && target.worker_device.is_some()
        && fs::read(state.run_dir(run).join("remote-ready")).is_ok_and(|b| b == format!("{run} view-v1").as_bytes());
    let command = Remote::keys(target, state, l, run, sync)?;
    Ok(Some(crate::terminal::Keyboard { command, sync }))
}

pub(crate) fn attach_browser(cfg: &Config, state: &State, id: &str) -> Result<(String, crate::terminal::Attachment)> {
    let l = Lease::read(state, id)?;
    let t = cfg.target(&l.target)?;
    ensure!(
        l.principal.is_none()
            && l.session.is_some()
            && l.state == Phase::Busy
            && t.connector().capabilities(t).has("sessions"),
        "session unavailable"
    );
    let run = l.run.as_deref().context("no running terminal")?;
    let meta = state.read_meta(run)?;
    ensure!(
        meta.is_live()
            && state.owner_alive(run)
            && meta.lease.as_deref() == Some(id)
            && meta.demand.principal.is_none()
            && meta.target.as_deref() == Some(&l.target),
        "session owner unavailable"
    );
    let remote = keyboard(cfg, state, &l, run, false)?;
    Ok((run.to_owned(), crate::terminal::Attachment::open(state, run, false, remote)?))
}
