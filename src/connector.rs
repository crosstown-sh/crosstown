//! One dispatch point for built-in targets. A machine provider hands a host
//! back to core. A one-shot executor owns the provider job and its receipts.
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

use crate::{
    capacity::{self, Reading, SlotReading},
    config::{Kind, Target},
    kind::{self, Job, Outcome, circleci::Cci, github::Gh, oracle, ssh::Remote},
    signals::Signals,
    state::{RunMeta, State, ci::Dispatch},
};

/// Only these fixed diagnoses may cross the boundary from a provider
/// error into saved checks and agent-visible history.
#[derive(Clone, Copy, Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckIssue {
    WorkerPlatformMismatch,
    WorkerUnavailable,
    WorkerUnreachable,
    RepositoryUnavailable,
    RepositoryPublic,
    ProjectMismatch,
    WorkflowUnavailable,
    WorkflowInactive,
    WorkflowPathMismatch,
    WorkflowUnreadable,
    WorkflowChanged,
}

impl CheckIssue {
    pub(crate) fn hint(self) -> &'static str {
        match self {
            Self::WorkerPlatformMismatch => {
                "The SSH host differs from the saved worker platform. Check the host and detect its platform again before running work."
            }
            Self::WorkerUnavailable => {
                "A matching xtd is unavailable. Run `xt doctor --ssh` and check the installed worker or xtd_path."
            }
            Self::WorkerUnreachable => "The worker is unreachable. Check power and network access before retrying.",
            Self::RepositoryUnavailable => {
                "Could not verify the private repository. Check the owner, repository and credential access."
            }
            Self::RepositoryPublic => "This repository is public. Use a private repository before sending source.",
            Self::ProjectMismatch => {
                "The App returned a different project. Verify the repository owner and installation."
            }
            Self::WorkflowUnavailable => {
                "Could not find the workflow. Check Actions access and the workflow on the default branch."
            }
            Self::WorkflowInactive => {
                "The workflow is inactive. Review it and check Actions settings before enabling it."
            }
            Self::WorkflowPathMismatch => {
                "The workflow path differs from the configured path. Verify the file under .github/workflows."
            }
            Self::WorkflowUnreadable => {
                "Could not read the workflow on the selected branch. Check the branch, file and Contents permission."
            }
            Self::WorkflowChanged => {
                "The workflow differs from this version of xt. Compare it with the output of `xt setup github` and review changes before merging."
            }
        }
    }
}

impl std::fmt::Display for CheckIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.hint())
    }
}

impl std::error::Error for CheckIssue {}

/// The order is shared by client placement and worker admission. A tag or
/// caller-supplied requirement never determines the runtime of a launch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    #[default]
    Host,
    Container,
    Vm,
}

impl Runtime {
    fn parse(name: &str) -> Result<Self> {
        match name {
            "host" => Ok(Self::Host),
            "container" => Ok(Self::Container),
            "vm" => Ok(Self::Vm),
            _ => bail!("unknown runtime, expected host, container or vm"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Container => "container",
            Self::Vm => "vm",
        }
    }

    pub fn host(&self) -> bool {
        *self == Self::Host
    }

    pub(crate) fn worker(target: &Target) -> Self {
        if target.worker_vm() {
            Self::Vm
        } else if target.worker_container() {
            Self::Container
        } else {
            Self::Host
        }
    }

    pub(crate) fn require(self, actual: Self) -> Result<()> {
        ensure!(actual >= self, "worker requires runtime {}, requested {}", self.name(), actual.name());
        Ok(())
    }
}

pub struct Cx<'a> {
    pub name: &'a str,
    pub target: &'a Target,
    pub state: &'a State,
}

/// Delivery and trust are independent of price. A self-hosted CI runner
/// can be free to use without gaining permission to receive a dirty tree.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    InPlace,
    Sandbox,
    Worker,
    Job,
}

#[derive(Clone, Copy, Serialize)]
pub struct Profile {
    pub delivery: Delivery,
    pub trust: &'static str,
}

#[derive(Serialize)]
pub struct Capabilities {
    #[serde(flatten)]
    pub profile: Profile,
    pub runtime: &'static str,
    pub features: Vec<&'static str>,
}

impl Capabilities {
    pub fn has(&self, feature: &str) -> bool {
        self.features.contains(&feature)
    }

    /// Tags cannot confer isolation. A request's runtime selector remains
    /// exact even when the target only specifies a minimum.
    pub(crate) fn validate_policy(&self, target: &Target) -> Result<()> {
        if let Some(minimum) = &target.runtime {
            ensure!(
                Runtime::parse(self.runtime)? >= Runtime::parse(minimum)?,
                "runtime {minimum} needed, offers {}",
                self.runtime
            );
        }
        if let Some(hosts) = &target.egress {
            ensure!(
                Runtime::parse(self.runtime)? >= Runtime::Container && self.has("egress_control"),
                "egress requires a container or VM connector with egress_control"
            );
            ensure!(hosts.len() <= 64, "egress accepts up to 64 hosts");
            let mut unique = std::collections::BTreeSet::new();
            for host in hosts {
                let label = |s: &str| {
                    (1..=63).contains(&s.len())
                        && !s.starts_with('-')
                        && !s.ends_with('-')
                        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                };
                ensure!(
                    host.len() <= 253
                        && host.split('.').all(label)
                        && host.rsplit_once('.').is_some_and(|(_, last)| last.as_bytes()[0].is_ascii_lowercase()),
                    "egress requires exact, lower-case DNS host names"
                );
                ensure!(unique.insert(host), "duplicate egress host");
            }
        }
        Ok(())
    }

    /// Match the connector contract and operator labels before contacting a
    /// provider. Return only the selectors that require native discovery.
    pub fn match_needs(
        &self,
        needs: &[String],
        tags: &[String],
    ) -> std::result::Result<Vec<crate::tags::Selector>, String> {
        use crate::tags::Selector;
        let mut labels = Vec::new();
        for need in needs {
            let supported = match need.split_once(':') {
                Some(("cap", name)) => self.has(name),
                Some(("tool", spec)) => {
                    self.has("software")
                        && (self.has("toolchains")
                            || !crate::software::managed::custom_name(spec.split('@').next().unwrap_or("")))
                }
                _ if need == "project-tools" => self.has("software"),
                Some(("runtime", value)) => self.runtime == value,
                Some(("trust", value)) => self.profile.trust == value,
                _ if crate::admission::Resources::tag(need) => self.has("resources"),
                _ => {
                    let selector = Selector::parse(need).ok_or_else(|| format!("invalid selector {need}"))?;
                    if matches!(
                        selector.name.as_str(),
                        "cap" | "trust" | "runtime" | "tool" | "cpu" | "mem" | "disk" | "project-tools"
                    ) && selector.name != *need
                    {
                        return Err(format!("invalid selector {need}, use {}:<value>", selector.name));
                    }
                    labels.push(selector);
                    continue;
                }
            };
            if !supported {
                return Err(need.clone());
            }
        }
        let mut pending = Vec::new();
        for label in &labels {
            let measured = crate::software::measured(needs, &label.name);
            if !measured && label.satisfied(&labels, tags) {
                continue;
            }
            let managed = self.has("toolchains")
                && crate::software::managed::custom_name(&label.name)
                && (measured || needs.iter().any(|s| s == "project-tools"));
            if !self.has("software") || (!managed && crate::software::detector(&label.name).is_none()) {
                return Err(label.to_string());
            }
            pending.push(label.clone());
        }
        Ok(pending)
    }
}

/// Read-only check for a provisional placement. Only an explicit lack
/// of capacity on every offer permits moving to another target.
pub type OfferProbe = fn(&Target, &State, Instant) -> Result<bool>;

pub trait Connector {
    fn offer_probe(&self) -> Option<OfferProbe> {
        None
    }
    fn profile(&self) -> Profile;
    /// A provider can spend beyond included units only after live cleanup proof.
    fn included_only(&self) -> bool {
        false
    }
    fn metered_machine(&self) -> bool {
        false
    }
    fn max_job_secs(&self, _target: &Target) -> Option<u64> {
        None
    }
    fn steps_secs(&self, _target: &Target) -> u64 {
        kind::JOB_STEPS_SECS
    }
    fn check_memory(&self, _target: &Target, gb: f64) -> Option<String> {
        Some(format!("can't promise {gb} GB of memory (--min-memory-gb requires selectable machine sizes)"))
    }
    fn capabilities(&self, target: &Target) -> Capabilities;
    /// A connection check must never acquire, launch, reconcile or stop a resource.
    fn check(&self, cx: &Cx) -> Result<String>;
    /// The member check may report capacity in preference order. None
    /// means the provider did not supply a signal for a single offer.
    fn check_with_capacity(&self, cx: &Cx) -> Result<Vec<Option<bool>>> {
        self.check(cx).map(|_| Vec::new())
    }
    fn doctor(&self, cx: &Cx) -> Result<String> {
        self.check(cx)
    }
    /// Static text only. Provider responses may contain sensitive data.
    fn connection_scope(&self) -> &'static str;
    fn connection_help(&self) -> &'static str {
        "Check the configured account, credentials and provider access."
    }
    fn probe(&self, cx: &Cx, software: crate::software::Scan) -> Result<Reading> {
        self.probe_until(cx, software, None)
    }
    fn probe_until(&self, _cx: &Cx, _software: crate::software::Scan, _deadline: Option<Instant>) -> Result<Reading> {
        bail!("a machine probe requires a local or SSH target")
    }
    fn check_billing(&self, _target: &Target, _account: &str, _routing: bool) -> Result<()> {
        bail!("connector does not report usage")
    }
    fn usage(&self, _target: &Target, _account: &str, _pool: &crate::billing::Pool) -> Result<crate::billing::Bill> {
        bail!("connector does not report usage")
    }
}

pub trait MachineProvider: Connector {
    fn acquire<'a>(&self, job: &Job<'a>) -> Result<Machine<'a>>;
    fn reconcile(&self, cx: &Cx, run: &RunMeta, slot: u32) -> Result<()>;
    fn settle(&self, _cx: &Cx, _record: &Dispatch, _cancel: bool) -> Result<u64> {
        bail!("machine does not support job-level settlement")
    }
    fn sweep(&self, _cx: &Cx) -> Result<i32> {
        bail!("this target has no provider inventory")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    Observe,
    Sweep,
    Cancel,
}

pub trait Executor: Connector {
    fn workspace_root(&self) -> &'static str;
    fn prepare_overlay(&self, _state: &State, _files: &mut BTreeMap<String, std::path::PathBuf>) -> Result<()> {
        Ok(())
    }
    fn exec(&self, job: &Job, signals: &Signals) -> Result<Outcome>;
    fn reconcile(&self, cx: &Cx, m: &RunMeta, record: &Dispatch, recovery: Recovery) -> Result<u64>;
    fn uses_scratch_branch(&self) -> bool {
        true
    }
    fn sweep(&self, cx: &Cx) -> Result<i32> {
        kind::scratch::sweep(cx)
    }
    fn validate_fetch(&self, _patterns: &[String]) -> Result<()> {
        Ok(())
    }
}

pub enum Machine<'a> {
    Local,
    Container,
    Vm,
    Remote { host: Remote, lease: Option<Box<dyn Lease + 'a>> },
}

pub trait Lease {
    fn release(self: Box<Self>, job: &Job) -> Result<()>;
}

pub enum Backend {
    Machine(&'static dyn MachineProvider),
    Executor(&'static dyn Executor),
}

impl Kind {
    pub fn backend(self) -> Backend {
        match self {
            Kind::Local => Backend::Machine(&Local),
            Kind::Container => Backend::Machine(&kind::container::Container),
            Kind::Vm => Backend::Machine(&kind::vm::Vm),
            Kind::Ssh | Kind::Xtd => Backend::Machine(&OwnedWorker),
            Kind::Oracle => Backend::Machine(&Oracle),
            Kind::External => Backend::Machine(&crate::external::External),
            Kind::Executor => Backend::Executor(&crate::external::executor::ExternalJob),
            Kind::Github => Backend::Executor(&Github),
            Kind::Circleci => Backend::Executor(&Circle),
        }
    }

    pub fn connector(self) -> &'static dyn Connector {
        match self.backend() {
            Backend::Machine(c) => c,
            Backend::Executor(c) => c,
        }
    }
}

impl Target {
    pub fn backend(&self) -> Backend {
        self.kind.backend()
    }
    pub fn connector(&self) -> &'static dyn Connector {
        self.kind.connector()
    }
    pub fn in_place(&self) -> bool {
        self.connector().profile().delivery == Delivery::InPlace
    }
    pub fn shares_host_resources(&self) -> bool {
        matches!(self.connector().profile().delivery, Delivery::InPlace | Delivery::Sandbox)
    }
    pub fn uses_worker(&self) -> bool {
        self.connector().profile().delivery == Delivery::Worker
    }
    pub fn owned_worker(&self) -> bool {
        self.uses_worker() && !self.kind.is_offsite()
    }
    pub fn worker_container(&self) -> bool {
        matches!(self.kind, Kind::Ssh | Kind::Xtd)
            && self.runtime.as_deref() == Some("container")
            && self.image.is_some()
    }
    pub fn worker_vm(&self) -> bool {
        matches!(self.kind, Kind::Ssh | Kind::Xtd) && self.runtime.as_deref() == Some("vm") && self.image.is_some()
    }
    pub fn worker_guest(&self) -> bool {
        self.worker_vm() || self.worker_container()
    }
    pub fn pinned_guest(&self) -> bool {
        self.worker_vm() || self.kind == Kind::Vm || self.pinned_container()
    }
    pub fn pinned_container(&self) -> bool {
        self.kind == Kind::Container || self.worker_container()
    }
    pub fn probes_worker(&self) -> bool {
        self.uses_worker() && self.connector().capabilities(self).has("resources")
    }
    pub fn workspace_paths(&self, state: &State, name: &str, workspace: &str, slot: u32) -> Result<(String, String)> {
        match self.backend() {
            Backend::Executor(exec) => {
                let home = exec.workspace_root();
                Ok((format!("{home}/xt-cache"), home.into()))
            }
            Backend::Machine(_) if self.pinned_guest() => Ok(("/xt/cache".into(), "/xt".into())),
            Backend::Machine(_) if self.in_place() => {
                let dir = state.local_slot_dir(name, slot);
                std::fs::create_dir_all(&dir)?;
                Ok((dir.display().to_string(), state.root.display().to_string()))
            }
            Backend::Machine(_) => {
                Ok((kind::ssh::slot_dir(self, workspace, slot), self.work_dir.clone().unwrap_or_default()))
            }
        }
    }
}

pub fn execute(job: &Job, signals: &Signals) -> Result<Outcome> {
    crate::proc::check(job.deadline)?;
    let provider = match job.target.backend() {
        Backend::Executor(executor) => return executor.exec(job, signals),
        Backend::Machine(provider) => provider,
    };
    match provider.acquire(job)? {
        Machine::Local => kind::local::run(job, signals),
        Machine::Container => kind::container::run(job, signals),
        Machine::Vm => kind::vm::run(job),
        Machine::Remote { host, lease } => {
            // A failed delivery or command still needs to release the lease.
            let result = kind::ssh::run(host, job, signals);
            if let Some(lease) = lease {
                lease.release(job)?;
            }
            result
        }
    }
}

pub(crate) struct Local;
struct OwnedWorker;
struct Oracle;
struct Github;
struct Circle;

fn owned_capabilities(t: &Target, profile: Profile) -> Capabilities {
    let mut features = vec!["live_log", "no_source", "resources"];
    let runtime = if t.worker_guest() {
        features.extend(["image", "offline", "egress_control"]);
        if t.image_manifest.is_some() {
            features.push("managed_image");
        }
        Runtime::worker(t).name()
    } else {
        features.extend(["persistent_cache", "software", "multi_exec", "tty"]);
        "host"
    };
    if t.wake.is_some() {
        features.push("wake");
    }
    if t.kind == Kind::Xtd {
        features.push(crate::identity::peer::direct::transport(t));
        if crate::identity::peer::direct::discovers(t) {
            features.push("lan_discovery");
        }
    }
    if t.toolchains {
        features.push("toolchains");
    }
    if t.sessions && !t.worker_guest() {
        features.push("sessions");
        if t.kind == Kind::Xtd {
            features.extend(["shared_sessions", "ssh_endpoint"]);
        }
        if profile.delivery == Delivery::Worker {
            features.push("ports");
        }
    }
    if t.worker_queue && profile.delivery == Delivery::Worker {
        features.push("worker_queue");
        if t.worker_device.is_some() {
            features.push("signed_worker");
        }
    }
    if t.browser {
        features.push("browser");
    }
    if t.tree != Some(crate::config::TreePolicy::Committed) {
        features.push("dirty_tree");
    }
    Capabilities { profile, runtime, features }
}

impl Connector for Local {
    fn connection_scope(&self) -> &'static str {
        "Local capacity and software"
    }
    fn connection_help(&self) -> &'static str {
        "Check the local software inventory and tool paths."
    }
    fn profile(&self) -> Profile {
        Profile { delivery: Delivery::InPlace, trust: "own" }
    }
    fn capabilities(&self, t: &Target) -> Capabilities {
        owned_capabilities(t, self.profile())
    }
    fn check(&self, cx: &Cx) -> Result<String> {
        Ok(format!("ok, {} slots on this machine", cx.target.capacity()))
    }
    fn probe_until(&self, cx: &Cx, software: crate::software::Scan, deadline: Option<Instant>) -> Result<Reading> {
        let mut inventory = software.inventory(None)?;
        if cx.target.toolchains
            && let Some(inv) = &mut inventory
        {
            crate::software::managed::advertise(&cx.state.root, inv, deadline)?;
        }
        let mut slots = Vec::new();
        for slot in 1..=cx.target.capacity() {
            let note = cx.state.slot_holder(cx.name, slot)?;
            let workspace = note
                .as_deref()
                .and_then(|s| s.split_whitespace().nth(1))
                .and_then(|id| cx.state.read_meta(id).ok())
                .map(|m| m.workspace)
                .or_else(|| cx.state.slot_last(cx.name, slot).map(|(ws, _)| ws));
            let cache_key = if note.is_some() { None } else { cx.state.slot_key(cx.name, slot) };
            slots.push(SlotReading { slot, busy: note.is_some(), workspace, cache_key });
        }
        let mut reading = capacity::read(&cx.state.root, slots)?;
        reading.software = inventory;
        Ok(reading)
    }
}

impl MachineProvider for Local {
    fn acquire<'a>(&self, job: &Job<'a>) -> Result<Machine<'a>> {
        ensure!(job.cwd.is_dir(), "working directory is no longer available");
        Ok(Machine::Local)
    }
    fn reconcile(&self, cx: &Cx, m: &RunMeta, _: u32) -> Result<()> {
        crate::state::local::reconcile(cx.state, &m.id)
    }
}

impl Connector for OwnedWorker {
    fn connection_scope(&self) -> &'static str {
        "Worker capacity and software"
    }
    fn connection_help(&self) -> &'static str {
        "Check the worker login, directory and native xtd build. Run xt targets --probe for diagnostics."
    }
    fn profile(&self) -> Profile {
        Profile { delivery: Delivery::Worker, trust: "own" }
    }
    fn capabilities(&self, t: &Target) -> Capabilities {
        owned_capabilities(t, self.profile())
    }
    fn check(&self, cx: &Cx) -> Result<String> {
        if cx.target.worker_vm() {
            let reading = self.probe(cx, crate::software::Scan::Capacity)?;
            let vm = reading.vm_image.context("missing worker VM confirmation")?;
            return Ok(format!("offline worker VM {}, {} vCPUs, {} MiB", vm.id, vm.cpus, vm.memory_mib));
        }
        if cx.target.worker_container() {
            let reading = self.probe(cx, crate::software::Scan::Capacity)?;
            let status = if reading.image_cached == Some(false) { "approved for download" } else { "verified" };
            return Ok(format!("offline worker image {status}, {} slots", reading.slots.len()));
        }
        if cx.target.kind == Kind::Xtd {
            let reading = self.probe(cx, crate::software::Scan::Capacity)?;
            return Ok(format!("answers, {} slots on paired worker", reading.slots.len()));
        }
        let remote = Remote::new(cx.target, cx.state)?;
        let w = crate::command::quote(&remote.work_dir);
        let check = format!(
            "uname -sm; for c in bash git tar; do command -v $c >/dev/null || echo \"missing $c\"; done; \
            command -v setsid >/dev/null || command -v perl >/dev/null || echo 'missing setsid'; \
            [ -d {w} ] && echo \"work dir there\" || echo \"work dir not made yet\""
        );
        let out = remote
            .capture(&["bash", "-c", &check], None, Some(Instant::now() + Duration::from_secs(30)), true)
            .context("doesn't answer")?;
        ensure!(out.status.success(), "doesn't answer: {}", String::from_utf8_lossy(&out.stderr).trim());
        let text = String::from_utf8_lossy(&out.stdout);
        let lines = text.lines().collect::<Vec<_>>();
        ensure!(!lines.iter().any(|l| l.starts_with("missing")), "answers: {}", lines.join("; "));
        let helper =
            remote.check_helper(cx.target, lines.first().context("SSH worker did not report its platform")?)?;
        Ok(format!("answers: {}, {helper}", lines.join("; ")))
    }
    fn probe_until(&self, cx: &Cx, software: crate::software::Scan, deadline: Option<Instant>) -> Result<Reading> {
        Remote::probe(cx.name, cx.target, cx.state, software, deadline)
    }
}

impl MachineProvider for OwnedWorker {
    fn acquire<'a>(&self, job: &Job<'a>) -> Result<Machine<'a>> {
        Ok(Machine::Remote { host: Remote::new(job.target, job.state)?, lease: None })
    }
    fn reconcile(&self, cx: &Cx, m: &RunMeta, slot: u32) -> Result<()> {
        Remote::recover(cx.target, cx.state, &m.workspace, slot, &m.id)
    }
}

impl Connector for Oracle {
    fn connection_scope(&self) -> &'static str {
        "Instance status access"
    }
    fn connection_help(&self) -> &'static str {
        "Check the account, instance identifier, region and signing key."
    }
    fn max_job_secs(&self, t: &Target) -> Option<u64> {
        Some(t.max_job_minutes.map_or(oracle::MAX_RUN_SECS, |m| m * 60) + self.steps_secs(t))
    }
    fn steps_secs(&self, t: &Target) -> u64 {
        oracle::overhead_secs(t)
    }
    fn check_memory(&self, t: &Target, gb: f64) -> Option<String> {
        (!t.shapes.iter().any(|s| oracle::has_memory(s.memory_gbs, gb)))
            .then(|| format!("has no size with {gb} GB of memory"))
    }
    fn profile(&self) -> Profile {
        Profile { delivery: Delivery::Worker, trust: "rented" }
    }
    fn capabilities(&self, _: &Target) -> Capabilities {
        Capabilities {
            profile: self.profile(),
            runtime: "host",
            features: vec!["live_log", "dirty_tree", "persistent_cache", "wake", "no_source"],
        }
    }
    fn check(&self, cx: &Cx) -> Result<String> {
        let instance = oracle::Vm::new(cx.name, cx.target, cx.state)?.instance()?;
        Ok(instance.state)
    }
    fn doctor(&self, cx: &Cx) -> Result<String> {
        oracle::Vm::new(cx.name, cx.target, cx.state)?.settle()
    }
}

impl MachineProvider for Oracle {
    fn acquire<'a>(&self, job: &Job<'a>) -> Result<Machine<'a>> {
        let host = Remote::new(job.target, job.state)?;
        let lease = oracle::acquire(job)?;
        Ok(Machine::Remote { host, lease: Some(Box::new(lease)) })
    }
    fn reconcile(&self, cx: &Cx, m: &RunMeta, slot: u32) -> Result<()> {
        OwnedWorker.reconcile(cx, m, slot)
    }
}

impl Connector for Github {
    fn connection_scope(&self) -> &'static str {
        "Private repository and workflow"
    }
    fn connection_help(&self) -> &'static str {
        "Check GitHub access, repository privacy and the workflow against xt setup github."
    }
    fn max_job_secs(&self, t: &Target) -> Option<u64> {
        Some(t.max_job_minutes.map_or(kind::GITHUB_JOB_SECS, |m| m * 60))
    }
    fn profile(&self) -> Profile {
        Profile { delivery: Delivery::Job, trust: "third_party" }
    }
    fn capabilities(&self, t: &Target) -> Capabilities {
        let mut features = vec!["dirty_tree", "keep"];
        if t.github_app.is_some() {
            features.push("project_repository");
        }
        Capabilities { profile: self.profile(), runtime: "host", features }
    }
    fn check(&self, cx: &Cx) -> Result<String> {
        Gh::new(cx.target)?.check()
    }
    fn check_billing(&self, t: &Target, account: &str, routing: bool) -> Result<()> {
        Gh::check_billing(t, account, routing)
    }
    fn usage(&self, t: &Target, account: &str, pool: &crate::billing::Pool) -> Result<crate::billing::Bill> {
        Gh::actions_usage(t, account, pool)
    }
}

impl Executor for Github {
    fn workspace_root(&self) -> &'static str {
        "$GITHUB_WORKSPACE"
    }
    fn exec(&self, job: &Job, signals: &Signals) -> Result<Outcome> {
        kind::github::run(job, signals)
    }
    fn reconcile(&self, cx: &Cx, m: &RunMeta, record: &Dispatch, recovery: Recovery) -> Result<u64> {
        Gh::new(cx.target)?.recover(&m.id, record, recovery == Recovery::Cancel)
    }
}

impl Connector for Circle {
    fn connection_scope(&self) -> &'static str {
        "CircleCI account access"
    }
    fn max_job_secs(&self, t: &Target) -> Option<u64> {
        Some(t.max_job_minutes.map_or(kind::CIRCLECI_JOB_SECS, |m| m * 60))
    }
    fn profile(&self) -> Profile {
        Profile { delivery: Delivery::Job, trust: "third_party" }
    }
    fn capabilities(&self, t: &Target) -> Capabilities {
        if t.executor.as_deref() == Some("machine") {
            Capabilities { profile: self.profile(), runtime: "host", features: vec!["dirty_tree"] }
        } else {
            Capabilities { profile: self.profile(), runtime: "container", features: vec!["dirty_tree", "image"] }
        }
    }
    fn check(&self, cx: &Cx) -> Result<String> {
        Cci::new(cx.target)?.check()
    }
}

impl Executor for Circle {
    fn workspace_root(&self) -> &'static str {
        "$HOME"
    }
    fn prepare_overlay(&self, state: &State, files: &mut BTreeMap<String, std::path::PathBuf>) -> Result<()> {
        let path = state.root.join("circleci-xt.yml");
        let text = kind::circleci::config();
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            crate::state::write_atomic(&path, text.as_bytes())?;
        }
        files.insert(kind::circleci::CONFIG_PATH.into(), path);
        Ok(())
    }
    fn exec(&self, job: &Job, signals: &Signals) -> Result<Outcome> {
        kind::circleci::run(job, signals)
    }
    fn reconcile(&self, cx: &Cx, m: &RunMeta, record: &Dispatch, recovery: Recovery) -> Result<u64> {
        Cci::new(cx.target)?.recover(m, record, recovery == Recovery::Cancel)
    }
}

/// A provider must positively identify a capacity refusal before core tries
/// another offer. A timeout, ambiguous response or policy error is terminal.
pub enum Attempt<T> {
    Acquired(T),
    NoCapacity(String),
}

pub enum Selection<T> {
    Acquired(T),
    Exhausted(Vec<String>),
}

pub fn try_offers<S, T>(
    offers: impl IntoIterator<Item = S>,
    deadline: Option<Instant>,
    mut try_one: impl FnMut(S) -> Result<Attempt<T>>,
) -> Result<Selection<T>> {
    let mut refusals = Vec::new();
    for offer in offers {
        crate::proc::check(deadline)?;
        match try_one(offer)? {
            Attempt::Acquired(value) => return Ok(Selection::Acquired(value)),
            Attempt::NoCapacity(reason) => refusals.push(reason),
        }
    }
    Ok(Selection::Exhausted(refusals))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_confirmed_capacity_refusals_try_the_next_offer() {
        let mut seen = Vec::new();
        let remaining = try_offers(["west", "east", "south"], None, |region| {
            seen.push(region);
            if region == "west" { Ok(Attempt::NoCapacity(region.into())) } else { Ok(Attempt::Acquired(region)) }
        })
        .unwrap();
        assert!(matches!(remaining, Selection::Acquired("east")));
        assert_eq!(seen, ["west", "east"]);
        seen.clear();
        let lost: Result<Selection<()>> = try_offers(["west", "east"], None, |region| {
            seen.push(region);
            bail!("start reply lost")
        });
        assert!(lost.is_err());
        assert_eq!(seen, ["west"]);
    }

    #[test]
    fn every_refused_size_is_reported_and_expired_deadlines_stop_fallback() {
        let result = try_offers([16, 8], None, |size| Ok(Attempt::<()>::NoCapacity(size.to_string()))).unwrap();
        assert!(matches!(result,Selection::Exhausted(v) if v==["16","8"]));
        let expired: Result<Selection<()>> =
            try_offers([16, 8], Some(Instant::now()), |_| panic!("attempt after deadline"));
        assert!(expired.is_err());
    }
}
