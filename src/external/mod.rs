//! Ephemeral machines provided by a trusted local adapter or a driver built
//! into xt. One resource per run, with a provider-side expiry even if the
//! submitting client dies.
pub(crate) mod driver;
mod endpoint;
pub(crate) mod executor;
mod io;
pub(crate) mod pool;
pub(crate) mod watchdog;
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::{
    config::{self, Target},
    connector::{Capabilities, Connector, Cx, Delivery, Lease, Machine, MachineProvider, Profile},
    kind::{Job, ssh::Remote},
    proc,
    state::{
        RunMeta,
        ci::{Dispatch, Event},
    },
    time,
};
use io::{Client, Status};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    account: String,
    #[serde(default)]
    pub env: Vec<String>,
    protocol: Option<Vec<String>>,
    cli: Option<io::Cli>,
    /// A provider API built into xt, in place of an adapter program.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) driver: Option<driver::Name>,
    /// The built-in driver's API, for a local fixture. Defaults to the provider's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    api_url: Option<String>,
    /// The IAM role EventBridge Scheduler assumes to end an EC2 instance (aws driver).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scheduler_role: Option<String>,
    /// A shared-credentials profile with static keys (aws driver).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile: Option<String>,
    #[serde(default)]
    dirty_tree: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pinned_ssh: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    watchdog: Option<watchdog::Endpoint>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Claim {
    name: String,
    pub lease: String,
    #[serde(default)]
    pub offer_index: usize,
    started: u64,
    expires_at: u64,
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    watchdog: Option<watchdog::Policy>,
    /// The provider's deletion operation, tracked until it completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletion: Option<String>,
}

impl Claim {
    fn new(lease: &str, limit: u64, offer_index: usize) -> Result<Self> {
        let mut bytes = [0u8; 16];
        SystemRandom::new().fill(&mut bytes).map_err(|_| anyhow::anyhow!("no entropy for provider claim"))?;
        let name = format!("xt-{}", crate::identity::hex(&bytes));
        let started = time::now_s();
        Ok(Self {
            name,
            lease: lease.to_owned(),
            offer_index,
            started,
            expires_at: started.checked_add(limit).context("provider lifetime overflow")?,
            id: None,
            watchdog: None,
            deletion: None,
        })
    }

    pub(crate) fn bound(&self) -> Result<u64> {
        ensure!(machine_name(&self.name) && self.id.as_deref().is_none_or(identifier), "invalid provider claim");
        self.expires_at.checked_sub(self.started).filter(|n| *n > 0).context("invalid provider lifetime")
    }
}

fn machine_name(s: &str) -> bool {
    s.strip_prefix("xt-").is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn identifier(s: &str) -> bool {
    s.len() <= 253 && config::valid_name(s) && s.starts_with(|c: char| c.is_ascii_alphanumeric()) && !s.contains("..")
}

fn host(address: &str, user: Option<&str>) -> Result<String> {
    let address = if let Ok(ip) = address.parse::<std::net::Ipv6Addr>() {
        format!("[{ip}]")
    } else {
        ensure!(
            address.len() <= 253
                && address.split('.').all(|part| identifier(part) && part.len() <= 63 && !part.ends_with('-')),
            "invalid provider SSH address"
        );
        address.to_owned()
    };
    Ok(user.map_or_else(|| address.clone(), |u| format!("{u}@{address}")))
}

fn validate_offers(t: &Target) -> Result<()> {
    validate_offer_list(&t.offer, &t.fallback_offers)
}

pub(crate) fn validate_offer_list(
    primary: &BTreeMap<String, String>,
    alternatives: &[BTreeMap<String, String>],
) -> Result<()> {
    ensure!(primary.keys().all(|s| identifier(s)), "invalid offer key");
    let mut seen = std::collections::BTreeSet::from([primary]);
    for other in alternatives {
        ensure!(other.keys().eq(primary.keys()), "fallback offers require the same keys as offer");
        ensure!(seen.insert(other), "duplicate provider offer");
    }
    Ok(())
}

/// Capacity is the only reason to advance. The selected adapter must be
/// returned to the caller before any resource allocation or job submission.
struct Request<'a> {
    state: &'a crate::state::State,
    id: &'a str,
    target_name: &'a str,
    target: &'a Target,
    deadline: Option<Instant>,
}

impl<'a> From<&Job<'a>> for Request<'a> {
    fn from(job: &Job<'a>) -> Self {
        Self { state: job.state, id: job.id, target_name: job.target_name, target: job.target, deadline: job.deadline }
    }
}

fn select_offer<A, I>(
    job: &Request,
    first: usize,
    mut probe: impl FnMut(usize) -> Result<(A, I, bool)>,
) -> Result<(usize, A, I)> {
    use crate::connector::{Attempt, Selection, try_offers};
    let candidates = first..=job.target.fallback_offers.len();
    match try_offers(candidates, job.deadline, |index| {
        let (api, inventory, mut available) = probe(index)?;
        if available && let Some(why) = driver::cooling(job.state, job.target, index)? {
            eprintln!("xt: {} offer {index} was refused: {why}", job.target_name);
            available = false;
        }
        if available {
            return Ok(Attempt::Acquired((index, api, inventory)));
        }
        job.state.record_ci(job.id, Event::OfferUnavailable(index))?;
        let reason = format!("{} offer {index} has no capacity", job.target_name);
        eprintln!("xt: {reason}");
        Ok(Attempt::NoCapacity(reason))
    })? {
        Selection::Acquired(selected) => Ok(selected),
        Selection::Exhausted(_) => bail!("no capacity on any provider offer"),
    }
}

pub fn validate(t: &Target) -> Result<()> {
    let spec = t.machine.as_ref().context("external targets require [providers.NAME.machine]")?;
    ensure!(
        t.provider.as_deref().is_some_and(|p| p != "own" && identifier(p)) && identifier(&spec.account),
        "invalid external provider name or account"
    );
    ensure!(
        t.work_dir.as_deref().is_some_and(|s| Path::new(s).is_absolute() && !s.contains(['\n', '\r'])),
        "external machines need an absolute work_dir"
    );
    ensure!(
        t.host.is_none() && t.user.as_deref().is_none_or(identifier),
        "use user for the SSH login and let the provider supply the host"
    );
    ensure!(
        t.max_job_minutes.is_some_and(|m| (2..=525600).contains(&m)),
        "external targets require max_job_minutes between 2 and 525600"
    );
    ensure!(
        t.cost.is_none() && t.budget.is_none() && t.cache.is_none(),
        "external machines use per-job minutes and ephemeral storage"
    );
    ensure!(
        spec.env
            .iter()
            .all(|s| crate::secrets::valid(s) && !matches!(s.as_str(), "PWD" | "TMPDIR") && !t.env.contains_key(s)),
        "invalid provider environment name"
    );
    ensure!(
        t.price_per_minute.is_none(),
        "external machines are limited to included minutes until live cleanup is proven"
    );
    ensure!(spec.api_url.is_none() || spec.driver.is_some(), "api_url is for a built-in driver");
    ensure!(
        (spec.scheduler_role.is_none() && spec.profile.is_none()) || spec.driver == Some(driver::Name::Aws),
        "scheduler_role and profile are for the aws driver"
    );
    endpoint::validate(t, spec)?;
    watchdog::validate(t, spec)?;
    validate_offers(t)?;
    if !t.fallback_offers.is_empty()
        && let Some(cli) = &spec.cli
    {
        cli.validate_alternatives(t)?;
    }
    match (&spec.protocol, &spec.cli, spec.driver) {
        (Some(argv), None, None) => io::program(argv),
        (None, Some(cli), None) => cli.validate(&t.offer, spec.watchdog.is_some()),
        (None, None, Some(name)) => driver::validate(name, t, spec),
        _ => bail!("choose one of a protocol program, a declarative CLI or a built-in driver"),
    }
}

pub struct External;

impl Connector for External {
    fn connection_scope(&self) -> &'static str {
        "Machine adapter inventory"
    }
    fn connection_help(&self) -> &'static str {
        "Check the adapter executable, account, token and list permission."
    }
    fn offer_probe(&self) -> Option<crate::connector::OfferProbe> {
        Some(|target, state, deadline| {
            for index in 0..=target.fallback_offers.len() {
                if Client::new(target, index, Some(deadline), true)?.preflight()?.1
                    && driver::cooling(state, target, index)?.is_none()
                {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }
    fn profile(&self) -> Profile {
        Profile { delivery: Delivery::Worker, trust: "rented" }
    }
    fn included_only(&self) -> bool {
        true
    }
    fn metered_machine(&self) -> bool {
        true
    }
    fn max_job_secs(&self, t: &Target) -> Option<u64> {
        t.max_job_minutes?.checked_mul(60)
    }
    fn steps_secs(&self, _: &Target) -> u64 {
        60
    }
    fn capabilities(&self, t: &Target) -> Capabilities {
        let mut features = vec!["live_log", "no_source"];
        if t.warm > 0 {
            features.push("warm_pool");
        }
        if t.machine.as_ref().is_some_and(|s| s.dirty_tree) {
            features.push("dirty_tree");
        }
        if t.machine.as_ref().is_some_and(|s| s.pinned_ssh) {
            features.push("pinned_ssh");
        }
        if t.machine.as_ref().is_some_and(|s| s.watchdog.is_some()) {
            features.push("watchdog");
        }
        Capabilities { profile: self.profile(), runtime: "host", features }
    }
    fn check(&self, cx: &Cx) -> Result<String> {
        self.check_with_capacity(cx)?;
        Ok("provider list verified, no machine created".into())
    }
    fn check_with_capacity(&self, cx: &Cx) -> Result<Vec<Option<bool>>> {
        (0..=cx.target.fallback_offers.len())
            .map(|index| {
                let signal = Client::new(cx.target, index, None, true)?.check_capacity()?;
                Ok(if driver::cooling(cx.state, cx.target, index)?.is_some() { Some(false) } else { signal })
            })
            .collect()
    }
}

struct Rental(Claim, Option<watchdog::Heartbeat>);

impl Lease for Rental {
    fn release(self: Box<Self>, job: &Job) -> Result<()> {
        let Rental(claim, heartbeat) = *self;
        drop(heartbeat);
        // Keep the command's exit even if the provider receipt was lost.
        // Its durable reservation remains open until settlement succeeds.
        if let Err(e) = release(&Request::from(job), &claim) {
            eprintln!("xt: machine {} release unconfirmed: {e:#}", claim.name);
        }
        Ok(())
    }
}

fn release(job: &Request, claim: &Claim) -> Result<()> {
    let seconds = Client::new(job.target, claim.offer_index, None, false)?.settle(job.state, claim, true)?;
    job.state.record_ci(job.id, Event::Confirm(seconds))
}

// An assigned address can precede sshd by minutes. Only retry the
// read-only probe. Do not hand off the worker until a fresh inspection
// still binds this endpoint to the original account, lease and machine.
fn ready_worker(
    job: &Request,
    claim: &Claim,
    key: Option<ring::signature::Ed25519KeyPair>,
    expected: Option<&str>,
) -> Result<(Remote, Option<watchdog::Heartbeat>, String)> {
    let limit = Instant::now() + Duration::from_secs(120);
    let deadline = Some(job.deadline.map_or(limit, |end| end.min(limit)));
    let api = Client::new(job.target, claim.offer_index, deadline, true)?;
    let mut delay = Duration::from_millis(150);
    let mut pinned = None;
    loop {
        proc::check(deadline)?;
        ensure!(time::now_s() < claim.expires_at, "provider lease expired");
        match api.connect(claim)? {
            Status::Present(_, fields) if fields.ready() => {
                let current = fields.endpoint(job.target)?;
                let fingerprint = crate::identity::hex(
                    ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(&current)?).as_ref(),
                );
                ensure!(expected.is_none_or(|v| v == fingerprint), "warm SSH endpoint changed");
                if !current.keys.is_empty() {
                    ensure!(
                        pinned.get_or_insert_with(|| current.clone()) == &current,
                        "provider SSH endpoint changed during startup"
                    );
                }
                let mut remote = current.remote(job.target, job.state, &claim.name)?;
                if remote.check_platform(job.target, deadline)? {
                    ensure!(
                        matches!(api.connect(claim)?, Status::Present(_, observed) if observed.ready() && observed.endpoint(job.target)? == current),
                        "provider SSH address changed or disappeared, or its port or keys changed"
                    );
                    if let Some(pins) = current.receipt()
                        && job.id == claim.lease
                    {
                        job.state.record_ci(job.id, Event::VerifiedSsh(pins))?;
                    }
                    let heartbeat = key
                        .map(|k| watchdog::Heartbeat::start(job.target, &remote, claim, k, job.deadline))
                        .transpose()?;
                    proc::check(deadline)?;
                    ensure!(time::now_s() < claim.expires_at, "provider lease expired");
                    return Ok((remote, heartbeat, fingerprint));
                }
            }
            Status::Absent(_) => bail!("machine disappeared during acquisition"),
            _ => {}
        }
        proc::sleep(delay, deadline)?;
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

fn acquire(job: &Request) -> Result<(Remote, Rental, String)> {
    let meta = job.state.read_meta(job.id)?;
    meta.ci.as_ref().context("missing reservation")?.verify(job.target_name, job.target)?;
    let limit = meta.limit_secs.context("missing lifetime")?;
    let mut first = 0;
    let (mut claim, id, key) = loop {
        let (index, api, existing) = select_offer(job, first, |index| {
            let api = Client::new(job.target, index, job.deadline, true)?;
            let (inventory, available) = api.preflight()?;
            Ok((api, inventory, available))
        })?;
        let mut claim = Claim::new(job.id, limit, index)?;
        ensure!(!existing.contains_key(&claim.name), "machine name already exists");
        let key = watchdog::provision(job.target, &mut claim)?;
        // The lifetime starts with the create request. Never send another
        // create, even when the first response is malformed or missing.
        job.state.record_ci(job.id, Event::IntendMachine(claim.clone()))?;
        match api.create(&claim)? {
            driver::Created::Id(id) => break (claim, id, key),
            // The provider's answer that it made nothing. Only a full
            // provider moves on, and it is left alone until its retry-after.
            driver::Created::Refused(refusal) => {
                if refusal.retry_after > 0 {
                    driver::cool(job.state, job.target, index, &refusal)?;
                }
                if !refusal.capacity {
                    job.state.record_ci(job.id, Event::Confirm(0))?;
                    bail!("{}", refusal.reason);
                }
                job.state.record_ci(job.id, Event::MachineRefused(index))?;
                eprintln!("xt: {} offer {index} refused: {}", job.target_name, refusal.reason);
                first = index + 1;
                if first > job.target.fallback_offers.len() {
                    bail!("no capacity on any provider offer");
                }
            }
        }
    };
    claim.id = Some(id.clone());
    let connect = || -> Result<(Remote, Option<watchdog::Heartbeat>, String)> {
        job.state.record_ci(job.id, Event::MachineIdentified(&id))?;
        ready_worker(job, &claim, key, None).context("checking provider SSH readiness")
    };
    match connect() {
        Ok((host, heartbeat, fingerprint)) => Ok((host, Rental(claim, heartbeat), fingerprint)),
        Err(e) => {
            if let Err(cleanup) = release(job, &claim) {
                eprintln!("xt: machine cleanup pending: {cleanup:#}");
            }
            Err(e)
        }
    }
}

impl MachineProvider for External {
    fn acquire<'a>(&self, job: &Job<'a>) -> Result<Machine<'a>> {
        let request = Request::from(job);
        if let Some(parent) = job.state.read_meta(job.id)?.warm_parent {
            let host = pool::borrow(&request, &parent).inspect_err(|_| {
                let _ = std::fs::write(job.state.run_dir(&parent).join("retire"), []);
            })?;
            return Ok(Machine::Remote { host, lease: None });
        }
        let (host, rental, _) = acquire(&request)?;
        Ok(Machine::Remote { host, lease: Some(Box::new(rental)) })
    }

    fn reconcile(&self, _: &Cx, _: &RunMeta, _: u32) -> Result<()> {
        bail!("external machine requires its original reservation")
    }

    fn settle(&self, cx: &Cx, record: &Dispatch, cancel: bool) -> Result<u64> {
        let claim = record.machine.as_ref().context("missing machine intent")?;
        ensure!(record.unavailable_offers.iter().copied().eq(0..claim.offer_index), "invalid machine offer history");
        let api = Client::new(cx.target, claim.offer_index, None, !cancel)?;
        let mut known = claim.clone();
        if cancel && known.id.is_none() {
            match api.inspect(&known)? {
                Status::Present(id, _) => {
                    // A lost create response requires a fresh account and lease
                    // match. Persist the recovered ID before requesting deletion.
                    cx.state.record_ci(&known.lease, Event::MachineIdentified(&id))?;
                    known.id = Some(id);
                }
                Status::Pending => bail!("machine identity is unconfirmed"),
                Status::Absent(n) => return Ok(n),
            }
        }
        api.settle(cx.state, &known, cancel)
    }

    fn sweep(&self, cx: &Cx) -> Result<i32> {
        let mut pending = false;
        let mut owners = BTreeMap::new();
        for m in cx.state.runs()? {
            if m.target.as_deref() != Some(cx.name) || !m.is_live() || m.ci.is_none() {
                continue;
            }
            if cx.state.owner_alive(&m.id)
                && m.ci.as_ref().is_some_and(|r| r.verify(cx.name, cx.target).is_ok())
                && let Some(claim) = cx.state.dispatch(&m.id)?.and_then(|d| d.machine)
                && let Some(id) = claim.id
            {
                owners.insert(claim.name, (id, claim.lease));
            }
        }
        let mut observed = BTreeMap::new();
        for index in 0..=cx.target.fallback_offers.len() {
            // An account-wide inventory can repeat across regions or sizes.
            for (name, machine) in Client::new(cx.target, index, None, true)?.list()? {
                if machine_name(&name) {
                    let active = owners.get(&name).is_some_and(|(id, lease)| machine.matches(cx.target, id, lease));
                    *observed.entry(name).or_insert(true) &= active;
                }
            }
        }
        for (name, active) in observed {
            if active {
                println!("{name}: active");
            } else {
                pending = true;
                println!("{name}: ownership or completion unconfirmed, left untouched");
            }
        }
        Ok(i32::from(pending))
    }
}
