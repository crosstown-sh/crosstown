//! Owned, one-shot Linux containers on a local engine. Never run the
//! command in place, including after a failed or ambiguous launch.
mod engine;
mod files;
mod images;
pub mod worker;
pub(crate) fn validate_worker(t: &Target) -> Result<()> {
    ensure!(t.image.as_deref().is_some_and(worker::valid_image), "worker container needs a complete sha256: image ID");
    ensure!(t.os().as_deref() == Some("linux"), "worker container must use Linux");
    ensure!(t.egress.as_ref().is_some_and(Vec::is_empty), "worker container requires egress = []");
    ensure!(
        t.is_own() && t.budget.is_none() && t.included_minutes.is_none() && t.billing.is_none(),
        "worker container requires an owned worker"
    );
    ensure!(t.cache.is_none() && t.cache_key_files.is_empty(), "worker containers cannot reuse caches");
    Ok(())
}
pub use engine::Engine;

use super::{Job, Outcome, Waited, local};
use crate::{
    config::{Config, Target, TreePolicy},
    connector::{Capabilities, Connector, Cx, Delivery, Local, Machine, MachineProvider, Profile},
    output::{Stream, tee},
    proc,
    signals::Signals,
    state::{RunMeta, RunState, State, write_atomic},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub struct Container;

pub(crate) fn validate(t: &Target) -> Result<()> {
    ensure!(t.container.is_some(), "container needs [providers.NAME.container]");
    ensure!(
        t.image.as_deref().is_some_and(worker::valid_image),
        "container image must be a complete local sha256: image ID"
    );
    ensure!(t.os().as_deref() == Some("linux"), "container must use Linux");
    if t.image_manifest.is_some() {
        images::Source::for_target(t)?;
    }
    ensure!(
        t.egress.as_ref().is_none_or(Vec::is_empty),
        "this engine supports offline jobs only for egress restrictions"
    );
    ensure!(
        t.is_own() && t.budget.is_none() && t.included_minutes.is_none() && t.billing.is_none(),
        "container requires a local owned engine"
    );
    ensure!(
        t.host.is_none()
            && t.work_dir.is_none()
            && t.ssh.is_none()
            && t.xtd_path.is_none()
            && t.cache.is_none()
            && t.cache_key_files.is_empty()
            && t.executor.is_none(),
        "container targets use an isolated checkout and local socket"
    );
    Ok(())
}

impl Connector for Container {
    fn connection_scope(&self) -> &'static str {
        "Container engine and image"
    }
    fn connection_help(&self) -> &'static str {
        "Check the local engine socket and pinned image."
    }
    fn profile(&self) -> Profile {
        Profile { delivery: Delivery::Sandbox, trust: "own" }
    }
    fn capabilities(&self, t: &Target) -> Capabilities {
        let mut features = vec!["image", "live_log", "resources", "no_source"];
        if t.image_manifest.is_some() {
            features.push("managed_image");
        }
        if t.tree != Some(TreePolicy::Committed) {
            features.push("dirty_tree");
        }
        if t.browser {
            features.push("browser");
        }
        if t.egress.as_ref().is_some_and(Vec::is_empty) {
            features.extend(["egress_control", "offline"]);
        }
        Capabilities { profile: self.profile(), runtime: "container", features }
    }
    fn check(&self, cx: &Cx) -> Result<String> {
        let e = engine(cx.target)?;
        e.destination(None, true)?;
        if cx.target.image_manifest.is_some() {
            let source = images::Source::for_target(cx.target)?;
            let plan = source.inspect(e, None)?;
            let status = if plan.cached { "cached and verified" } else { "approved for download" };
            return Ok(format!("local Linux image {status} ({}), {} slots", source.arch(), cx.target.capacity()));
        }
        let arch = e.image(cx.target, None)?;
        Ok(format!("local Linux image verified ({arch}), {} slots", cx.target.capacity()))
    }
    fn probe_until(
        &self,
        cx: &Cx,
        _software: crate::software::Scan,
        deadline: Option<Instant>,
    ) -> Result<crate::capacity::Reading> {
        let mut reading = Local.probe_until(cx, crate::software::Scan::Capacity, deadline)?;
        if cx.target.image_manifest.is_some() {
            let source = images::Source::for_target(cx.target)?;
            let e = engine(cx.target)?;
            e.destination(deadline, true)?;
            reading.image_cached = Some(source.inspect(e, deadline)?.cached);
        } else {
            let e = engine(cx.target)?;
            e.destination(deadline, true)?;
            e.image(cx.target, deadline)?;
            reading.image_cached = Some(true);
        }
        Ok(reading)
    }
}
impl MachineProvider for Container {
    fn acquire<'a>(&self, _: &Job<'a>) -> Result<Machine<'a>> {
        Ok(Machine::Container)
    }
    fn sweep(&self, cx: &Cx) -> Result<i32> {
        let mut pending = false;
        for m in cx.state.runs()? {
            if m.target.as_deref() != Some(cx.name)
                || m.state != RunState::Running
                || !m.container()
                || !cx.state.owner_gone(&m.id)?
            {
                continue;
            }
            if let Err(e) = reap(cx, &m) {
                eprintln!("xt: container {} still pending: {e:#}", m.id);
                pending = true;
            } else {
                println!("container {} reconciled", m.id);
            }
        }
        Ok(i32::from(pending))
    }
    fn reconcile(&self, cx: &Cx, m: &RunMeta, _: u32) -> Result<()> {
        ensure!(
            m.execution.as_ref() == Some(&crate::state::Execution::for_target(cx.target)),
            "run was not a container"
        );
        recover(cx.state, &m.id, cx.target)
    }
}

fn engine(t: &Target) -> Result<&Engine> {
    t.container.as_ref().context("missing local container engine")
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    name: String,
    claim: String,
    destination: String,
    image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_policy: Option<String>,
    arch: String,
    offline: bool,
    attempted: bool,
    id: Option<String>,
    confirmed: bool,
    ready_us: Option<u64>,
    exit: Option<i32>,
    removed: bool,
}

impl Receipt {
    fn new(
        dir: &Path,
        destination: String,
        arch: String,
        image: &str,
        offline: bool,
        image_policy: Option<String>,
    ) -> Result<Self> {
        let mut random = [0u8; 32];
        use ring::rand::SecureRandom;
        ring::rand::SystemRandom::new().fill(&mut random).map_err(|_| anyhow::anyhow!("missing random source"))?;
        ensure!(!dir.join("remote.json").try_exists()?, "container launch already recorded");
        let receipt = Receipt {
            name: format!("xt-{}", crate::identity::hex(&random[..16])),
            claim: crate::identity::hex(&random[16..]),
            destination,
            arch,
            image: image.into(),
            image_policy,
            offline,
            attempted: false,
            id: None,
            confirmed: false,
            ready_us: None,
            removed: false,
            exit: None,
        };
        receipt.save(dir)?;
        Ok(receipt)
    }
    fn create(&mut self, dir: &Path, e: &Engine, deadline: Option<Instant>) -> Result<String> {
        self.attempted = true;
        self.save(dir)?;
        let workspace = dir.join("sandbox").canonicalize()?;
        let id = e.create(self, &workspace, deadline)?;
        self.id = Some(id.clone());
        self.save(dir)?;
        e.before_start(self, &id, &workspace)?;
        self.confirmed = true;
        self.ready_us = Some(crate::time::now_us());
        self.save(dir)?;
        Ok(id)
    }

    fn network(&self) -> &'static str {
        if self.offline { "none" } else { "bridge" }
    }
    fn read(dir: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&fs::read(dir.join("remote.json"))?)?)
    }
    fn save(&self, dir: &Path) -> Result<()> {
        write_atomic(&dir.join("remote.json"), &serde_json::to_vec(self)?)?;
        Ok(())
    }
    fn release(&mut self, dir: &Path, e: &Engine) -> Result<()> {
        if self.attempted && !self.removed {
            e.remove(self)?;
            self.save(dir)?;
        }
        Ok(())
    }
}

pub(crate) fn pending(state: &State, id: &str) -> bool {
    let dir = state.run_dir(id);
    if !dir.join("remote.json").try_exists().unwrap_or(true) {
        return false;
    }
    Receipt::read(&dir).map_or(true, |r| r.attempted && !r.removed)
}

pub(crate) fn reap(cx: &Cx, m: &RunMeta) -> Result<()> {
    ensure!(
        cx.target.container.is_some() && m.container() && cx.state.owner_gone(&m.id)?,
        "container target or owner changed"
    );
    let dir = cx.state.run_dir(&m.id);
    // Exits are immutable once observed. Hold the supervisor lock so
    // recovery cannot misclassify an exit still being written.
    let _lock =
        cx.state.try_lock(&format!("runs/{}/container.lock", m.id))?.context("container supervisor still active")?;
    let mut r = dir.join("remote.json").try_exists()?.then(|| Receipt::read(&dir)).transpose()?;
    let exit = r.as_ref().and_then(|v| v.exit);
    let next = if exit.is_some() { RunState::Done } else { RunState::Cancelled };
    cx.state.transition(&mut m.clone(), next, |record| {
        if let Some(r) = r.as_mut() {
            r.release(&dir, engine(cx.target)?)?;
        }
        files::discard(&dir.join("sandbox"))?;
        record.exit = exit;
        Ok(())
    })
}

// Serialize with the supervisor even if the original owner was killed.
// A changed engine can never turn another daemon's empty list into proof.
pub(crate) fn recover(state: &State, id: &str, t: &Target) -> Result<()> {
    let dir = state.run_dir(id);
    let _lock = state.try_lock(&format!("runs/{id}/container.lock"))?.context("container supervisor still active")?;
    if dir.join("remote.json").try_exists()? {
        let mut receipt = Receipt::read(&dir)?;
        receipt.release(&dir, engine(t)?)?;
    }
    files::discard(&dir.join("sandbox"))
}

fn connected(state: &State, run: &str, signals: &Signals) -> bool {
    let mut control = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd. EOF means cancellation even while
    // the caller is still alive and waiting for cleanup.
    let clear = unsafe { libc::poll(&mut control, 1, 0) } == 0;
    clear && state.owner_alive(run) && signals.stop().is_none()
}

fn launch(state: &State, run: &str, receipt: &mut Receipt, e: &Engine, signals: &Signals) -> Result<i32> {
    let dir = state.run_dir(run);
    ensure!(connected(state, run, signals), "container lost its owner before creation");
    let id = receipt.create(&dir, e, None)?;
    ensure!(connected(state, run, signals), "container lost its owner before launch");
    let mut child =
        e.cmd().args(["container", "start", "--attach", &id]).stdin(Stdio::null()).process_group(0).spawn()?;
    let result = local::watch(&mut child, signals, None, None, None);
    if result.is_err() {
        proc::terminate(&mut child);
    }
    let code = result?;
    if !connected(state, run, signals) {
        return Ok(crate::run::CANCELLED);
    }
    let exit = e.exit(receipt, &id)?;
    ensure!(code == exit, "container attachment ended without matching exit status");
    receipt.exit = Some(exit);
    receipt.save(&dir)?;
    Ok(exit)
}

pub(crate) fn supervise(state: &State, cfg: &Config, id: &str, signals: &Signals) -> Result<i32> {
    ensure!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "invalid run ID");
    let dir = state.run_dir(id);
    let _lock = state.lock(&format!("runs/{id}/container.lock"))?;
    let m = state.read_meta(id)?;
    // SAFETY: getppid has no preconditions.
    let parent = unsafe { libc::getppid() };
    ensure!(m.pid == parent as u32 && state.owner_alive(id) && m.state == RunState::Running, "container owner changed");
    let t = cfg.target(m.target.as_deref().context("missing target")?)?;
    let e = engine(t)?;
    let mut r = Receipt::read(&dir)?;
    ensure!(
        !r.attempted
            && r.id.is_none()
            && !r.removed
            && t.image.as_ref() == Some(&r.image)
            && r.image_policy == image_policy(t)?
            && r.offline == t.egress.is_some()
            && r.destination == e.destination(None, true)?,
        "container launch settings changed"
    );
    let result = launch(state, id, &mut r, e, signals);
    r.release(&dir, e)?;
    if !state.owner_alive(id) {
        files::discard(&dir.join("sandbox"))?;
    }
    result
}

pub(crate) fn approved_arch(t: &Target) -> Option<String> {
    images::Source::for_target(t).ok().map(|s| s.arch().to_owned())
}

fn image_policy(t: &Target) -> Result<Option<String>> {
    t.image_manifest.as_ref().map(|_| images::Source::for_target(t)?.hash()).transpose()
}

pub(crate) fn run(job: &Job, signals: &Signals) -> Result<Outcome> {
    let dir = job.state.run_dir(job.id);
    let started_us = crate::time::now_us();
    let root = dir.join("sandbox");
    let e = engine(job.target)?;
    let destination = e.destination(job.deadline, true)?;
    let mut pulled = None;
    let arch = if job.target.image_manifest.is_some() {
        let source = images::Source::for_target(job.target)?;
        let host = images::Host { work: &job.state.root, engine: e, destination: &destination, deadline: job.deadline };
        pulled = Some(source.prepare(
            host,
            || {
                let current = Config::load()?;
                let target = current.target(job.target_name)?;
                ensure!(
                    target.kind == crate::config::Kind::Container
                        && engine(target)? == e
                        && images::Source::for_target(target)? == source,
                    "local image policy changed"
                );
                Ok(())
            },
            || signals.stop().is_some(),
        )?);
        let _ = crate::placement::local_image_ready(job.state, job.target_name, job.target);
        source.arch().to_owned()
    } else {
        e.image(job.target, job.deadline)?
    };
    files::prepare(job, &root)?;
    proc::check(job.deadline)?;
    Receipt::new(
        &dir,
        destination,
        arch,
        job.target.image.as_deref().context("missing image")?,
        job.target.egress.is_some(),
        image_policy(job.target)?,
    )?;
    let mut supervisor = Command::new(std::env::current_exe()?);
    supervisor
        .env_clear()
        .env("HOME", crate::config::home())
        .env("XT_CONFIG", crate::config::config_path())
        .env("XT_STATE_DIR", &job.state.root)
        .args(["__supervise-container", job.id])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = supervisor.spawn().context("cannot start container supervisor")?;
    let control = child.stdin.take().context("missing control pipe")?;
    let pipes = vec![
        tee(child.stdout.take().context("missing stdout")?, Stream::Out, job.log.clone()),
        tee(child.stderr.take().context("missing stderr")?, Stream::Err, job.log.clone()),
    ];
    let waited = super::wait_child(&mut child, signals, job.deadline)?;
    drop(control);
    if !matches!(waited, Waited::Exited(_)) {
        ensure!(
            super::wait_for(&mut child, Duration::from_secs(12))?.is_some(),
            "container supervisor still cleaning up"
        );
    }
    ensure!(super::join_all(pipes), "lost container output");
    match waited {
        Waited::Exited(_) => (),
        Waited::Stop(_) => return Ok(Outcome::Cancelled),
        Waited::Deadline => return Ok(Outcome::TimedOut),
    };
    let mut r = Receipt::read(&dir)?;
    let code = r.exit.context("container command exit unconfirmed")?;
    ensure!(r.confirmed, "container launch unconfirmed");
    if let Some(us) = r.ready_us.and_then(|end| end.checked_sub(started_us)) {
        job.startup.record_millis(us / 1000);
    }
    // The engine's verified exit is authoritative even if an acknowledgement
    // of removal was lost. Never rerun the command to retrieve it.
    if let Err(e) = r.release(&dir, engine(job.target)?) {
        eprintln!("xt: container cleanup pending: {e:#}");
        return Ok(Outcome::Exited(code));
    }
    // Older kernels may have no peak counter. Keep the conservative
    // unmeasured admission rule rather than trusting the client's RSS.
    let _ = files::measure(job, &root, code, pulled);
    if let Err(error) = files::collect(job, &root, code) {
        eprintln!("xt: cannot collect container outputs: {error:#}");
        return Ok(Outcome::Exited(if code == 0 { crate::run::CANNOT_RUN } else { code }));
    }
    Ok(Outcome::Exited(code))
}
