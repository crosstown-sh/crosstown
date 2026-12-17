//! A trusted local adapter for providers that run a command without SSH.
//! The command crosses the boundary exactly once, in submit. Every later
//! operation refers to the durable claim and (when known) the provider ID.
mod transfer;

use super::{Claim, identifier, io, machine_name};
use crate::{
    config::Target,
    connector::{Capabilities, Connector, Cx, Delivery, Executor, Profile, Recovery},
    kind::{Job, Outcome},
    proc,
    signals::Signals,
    state::{
        RunMeta,
        ci::{Dispatch, Event},
    },
    time,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub(crate) use transfer::discard;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    account: String,
    protocol: Vec<String>,
    runtime: String,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    dirty_tree: bool,
    // A change to the policy for new work must not block old job cleanup.
    // Serialization here is used for the recovery destination digest.
    #[serde(default, skip_serializing)]
    egress_control: bool,
}

pub(crate) fn validate(t: &Target) -> Result<()> {
    let s = t.job_provider.as_ref().context("executor needs [providers.NAME.executor]")?;
    ensure!(
        t.provider.as_deref().is_some_and(|n| n != "own" && identifier(n)) && identifier(&s.account),
        "invalid executor provider or account"
    );
    ensure!(matches!(s.runtime.as_str(), "host" | "container" | "vm"), "invalid executor runtime");
    ensure!(!s.egress_control || s.runtime != "host", "host executor cannot offer egress_control");
    ensure!(
        t.max_job_minutes.is_some_and(|m| (2..=525600).contains(&m)),
        "executor needs max_job_minutes between 2 and 525600"
    );
    ensure!(
        t.price_per_minute.is_none() && t.cost.is_none() && t.budget.is_none(),
        "external executors require included minutes"
    );
    ensure!(
        t.host.is_none()
            && t.ssh.is_none()
            && t.work_dir.is_none()
            && t.cache.is_none()
            && t.lease_ttl.is_none()
            && t.linger.is_none()
            && t.push_url.is_none()
            && t.repo.is_none()
            && t.executor.is_none()
            && t.credential_hosts.is_empty(),
        "executor supports one-shot provider jobs only"
    );
    ensure!(
        s.env
            .iter()
            .all(|k| crate::secrets::valid(k) && !matches!(k.as_str(), "PWD" | "TMPDIR") && !t.env.contains_key(k)),
        "invalid adapter environment name"
    );
    ensure!(
        t.env.keys().all(|k| !crate::snapshot::looks_secret_name(k)),
        "executor job environment contains a credential name"
    );
    io::program(&s.protocol)?;
    super::validate_offers(t)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    exit: i32,
    sha256: String,
}

pub struct ExternalJob;

impl Connector for ExternalJob {
    fn connection_scope(&self) -> &'static str {
        "Job adapter inventory"
    }
    fn connection_help(&self) -> &'static str {
        "Check the adapter executable, account, token and inventory access."
    }
    fn offer_probe(&self) -> Option<crate::connector::OfferProbe> {
        Some(|target, _, deadline| {
            for index in 0..=target.fallback_offers.len() {
                if Api::new(target, index, Some(deadline), true)?.preflight()?.2 {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }
    fn profile(&self) -> Profile {
        Profile { delivery: Delivery::Job, trust: "third_party" }
    }
    fn included_only(&self) -> bool {
        true
    }
    fn max_job_secs(&self, t: &Target) -> Option<u64> {
        t.max_job_minutes?.checked_mul(60)
    }
    fn steps_secs(&self, _: &Target) -> u64 {
        60
    }
    fn capabilities(&self, t: &Target) -> Capabilities {
        let runtime = match t.job_provider.as_ref().map(|s| s.runtime.as_str()) {
            Some("container") => "container",
            Some("vm") => "vm",
            _ => "host",
        };
        let mut features = vec![];
        if t.provider_secrets.is_some() {
            features.push("provider_secrets");
        }
        if t.job_provider.as_ref().is_some_and(|s| s.dirty_tree) {
            features.push("dirty_tree");
        }
        if let Some(hosts) = &t.egress
            && t.job_provider.as_ref().is_some_and(|s| s.egress_control)
            && matches!(runtime, "container" | "vm")
        {
            features.push("egress_control");
            if hosts.is_empty() {
                features.push("offline");
            }
        }
        Capabilities { profile: self.profile(), runtime, features }
    }
    fn check(&self, cx: &Cx) -> Result<String> {
        self.check_with_capacity(cx)?;
        Ok("executor inventory verified, no job submitted".into())
    }
    fn check_with_capacity(&self, cx: &Cx) -> Result<Vec<Option<bool>>> {
        (0..=cx.target.fallback_offers.len())
            .map(|i| {
                let mut api = Api::new(cx.target, i, None, true)?;
                api.secrets = cx.target.provider_secrets.as_deref();
                api.report().map(|(_, _, signal)| signal)
            })
            .collect()
    }
}

#[derive(Debug)]
enum Status {
    Pending,
    Running,
    Finished(Receipt),
    Cancelled,
    Absent(u64),
}

type Inventory = BTreeMap<String, (String, String)>;

struct Api<'a> {
    target: &'a Target,
    spec: &'a Spec,
    egress: Option<&'a [String]>,
    secrets: Option<&'a [String]>,
    offer: &'a BTreeMap<String, String>,
    require_capacity: bool,
    deadline: Option<Instant>,
    interruptible: bool,
}

impl<'a> Api<'a> {
    fn new(t: &'a Target, index: usize, deadline: Option<Instant>, interruptible: bool) -> Result<Self> {
        let spec = t.job_provider.as_ref().context("missing executor provider")?;
        let offer =
            if index == 0 { &t.offer } else { t.fallback_offers.get(index - 1).context("unknown executor offer")? };
        Ok(Self {
            target: t,
            spec,
            offer,
            egress: t.egress.as_deref(),
            secrets: None,
            require_capacity: !t.fallback_offers.is_empty(),
            deadline,
            interruptible,
        })
    }

    fn call(&self, op: &str, claim: Option<&Claim>, data: Value) -> Result<Value> {
        let mut request = json!({"version":1,"operation":op,"account":self.spec.account,"offer":self.offer,"runtime":self.spec.runtime});
        if let Some(hosts) = self.egress
            && matches!(op, "list" | "submit")
        {
            request["egress"] = json!(hosts);
        }
        if let Some(names) = self.secrets
            && matches!(op, "list" | "submit")
        {
            request["secret_names"] = json!(names);
        }
        if let Some(c) = claim {
            request["name"] = json!(c.name);
            request["lease"] = json!(c.lease);
            request["expires_at"] = json!(c.expires_at);
            request["id"] = json!(c.id);
        }
        if !data.is_null() {
            request["data"] = data;
        }
        let mut input = serde_json::to_vec(&request)?;
        input.push(b'\n');
        let v = io::invoke(
            self.target,
            &self.spec.protocol,
            &self.spec.env,
            Some(&input),
            self.deadline,
            self.interruptible,
            false,
        )?;
        ensure!(
            v["version"] == 1 && v["operation"] == op && v["account"] == self.spec.account && v["ok"] == true,
            "unconfirmed executor {op} reply"
        );
        if let Some(c) = claim {
            ensure!(v["name"] == c.name && v["lease"] == c.lease, "executor claim changed");
            if let Some(id) = &c.id {
                ensure!(v["id"] == *id, "executor job id changed");
            }
        }
        Ok(v)
    }

    fn confirm_secrets(&self, v: &Value, field: &str) -> Result<()> {
        if let Some(names) = self.secrets {
            ensure!(
                v[field] == true && v["secret_names"] == json!(names),
                "executor provider secrets unconfirmed ({field})"
            );
        } else {
            ensure!(v.get("secret_names").is_none() && v.get(field).is_none(), "unexpected executor provider secrets");
        }
        Ok(())
    }

    // Query the authenticated adapter before packaging any source. Bind
    // submission to the exact private destination returned by its API.
    fn preflight(&self) -> Result<(Inventory, String, bool)> {
        let (inventory, destination, signal) = self.report()?;
        Ok((inventory, destination, signal.unwrap_or(true)))
    }

    fn report(&self) -> Result<(Inventory, String, Option<bool>)> {
        let v = self.call("list", None, Value::Null)?;
        self.parse_report(&v)
    }

    fn parse_report(&self, v: &Value) -> Result<(Inventory, String, Option<bool>)> {
        ensure!(v["private"] == true, "executor destination privacy unconfirmed");
        if let Some(hosts) = self.egress {
            ensure!(
                v["egress_supported"] == true && v["egress"] == json!(hosts),
                "executor egress policy unsupported or unconfirmed"
            );
        }
        self.confirm_secrets(v, "secrets_available")?;
        let destination =
            v["destination"].as_str().filter(|s| identifier(s)).context("executor destination unconfirmed")?;
        let available = match v.get("available") {
            None if !self.require_capacity => None,
            Some(Value::Bool(b)) => Some(*b),
            _ => bail!("executor capacity unconfirmed"),
        };
        Ok((self.inventory(v)?, destination.to_owned(), available))
    }

    fn inventory(&self, v: &Value) -> Result<Inventory> {
        let mut items = Inventory::new();
        for item in v["jobs"].as_array().context("missing executor inventory")? {
            let field = |key: &str| -> Result<String> {
                Ok(item[key].as_str().filter(|s| identifier(s)).context("invalid executor identifier")?.to_owned())
            };
            ensure!(item["account"] == self.spec.account, "wrong executor account");
            let name = field("name")?;
            ensure!(items.insert(name, (field("id")?, field("lease")?)).is_none(), "duplicate executor job");
        }
        Ok(items)
    }

    fn inspect(&self, c: &Claim) -> Result<(Status, Option<String>)> {
        let v = self.call("inspect", Some(c), Value::Null)?;
        let state = v["state"].as_str().context("missing executor state")?;
        if state == "absent" {
            let seconds = v["seconds"].as_u64().context("missing executor charge")?;
            ensure!(seconds <= c.bound()? && (seconds > 0 || c.id.is_none()), "invalid executor charge");
            return Ok((Status::Absent(seconds), None));
        }
        if state == "pending" {
            return Ok((Status::Pending, None));
        }
        let id = job_id(&v)?;
        let status = match state {
            "running" => Status::Running,
            "cancelled" => Status::Cancelled,
            "finished" => {
                let exit = v["exit"].as_u64().filter(|n| *n <= 255).context("invalid executor exit")? as i32;
                let digest = v["sha256"]
                    .as_str()
                    .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
                    .context("invalid output digest")?;
                Status::Finished(Receipt { exit, sha256: digest.to_string() })
            }
            _ => bail!("unexpected executor status"),
        };
        Ok((status, Some(id)))
    }

    fn settle(&self, c: &Claim, output: Option<&Receipt>, recovery: Recovery) -> Result<u64> {
        let (mut state, _) = self.inspect(c)?;
        if let Status::Absent(seconds) = state {
            return Ok(seconds);
        }
        ensure!(recovery != Recovery::Observe, "executor job still exists");
        ensure!(c.id.is_some(), "missing confirmed executor id");
        if recovery == Recovery::Cancel && matches!(state, Status::Running) && output.is_none() {
            self.call("cancel", Some(c), Value::Null)?;
            state = self.inspect(c)?.0;
        }
        match state {
            Status::Absent(seconds) => return Ok(seconds),
            Status::Finished(receipt) => ensure!(output.is_none_or(|r| *r == receipt), "executor result changed"),
            Status::Cancelled if output.is_none() => (),
            _ => bail!("executor completion unconfirmed"),
        }
        self.call("release", Some(c), Value::Null)?;
        match self.inspect(c)?.0 {
            Status::Absent(seconds) => Ok(seconds),
            _ => bail!("executor release unconfirmed"),
        }
    }
}

fn job_id(v: &Value) -> Result<String> {
    Ok(v["id"].as_str().filter(|id| identifier(id)).context("invalid executor job id")?.to_owned())
}

impl Executor for ExternalJob {
    fn workspace_root(&self) -> &'static str {
        "$XT_ROOT"
    }
    fn uses_scratch_branch(&self) -> bool {
        false
    }
    fn validate_fetch(&self, patterns: &[String]) -> Result<()> {
        transfer::validate_fetch(patterns)
    }

    fn exec(&self, job: &Job, _: &Signals) -> Result<Outcome> {
        let meta = job.state.read_meta(job.id)?;
        meta.ci.as_ref().context("missing executor reservation")?.verify(job.target_name, job.target)?;
        let (index, api, (existing, destination)) = super::select_offer(&super::Request::from(job), 0, |index| {
            let mut api = Api::new(job.target, index, job.deadline, true)?;
            api.secrets = job.env.provider_secrets.as_deref();
            let (inventory, destination, available) = api.preflight()?;
            Ok((api, (inventory, destination), available))
        })?;
        let staging = transfer::Staging::new(job)?;
        let mut input = staging.package(job)?;
        input["destination"] = json!(destination);
        let mut claim = Claim::new(job.id, meta.limit_secs.context("missing executor lifetime")?, index)?;
        ensure!(!existing.contains_key(&claim.name), "executor job already exists");
        proc::check(job.deadline)?;
        job.state
            .record_ci(job.id, Event::IntendJob { claim: claim.clone(), egress: api.egress, secrets: api.secrets })?;
        let v = api.call("submit", Some(&claim), input)?;
        ensure!(v["destination"] == destination && v["private"] == true, "executor destination changed");
        ensure!(v["expires_at"] == claim.expires_at, "executor expiry not confirmed");
        if let Some(hosts) = api.egress {
            ensure!(
                v["egress_enforced"] == true && v["egress"] == json!(hosts),
                "executor egress enforcement unconfirmed"
            );
        }
        api.confirm_secrets(&v, "secrets_bound")?;
        let id = job_id(&v)?;
        claim.id = Some(id.clone());
        let mut receipt = None;
        let result = (|| -> Result<Outcome> {
            job.state.record_ci(job.id, Event::JobIdentified { id: &id, submission_confirmed: true })?;
            staging.discard_payload()?;
            let mut delay = Duration::from_millis(200);
            let completed = loop {
                proc::check(job.deadline)?;
                ensure!(time::now_s() < claim.expires_at, "executor lifetime reached");
                match api.inspect(&claim)?.0 {
                    Status::Finished(r) => break r,
                    Status::Cancelled => return Ok(Outcome::Cancelled),
                    Status::Absent(_) => bail!("executor ended without a result"),
                    Status::Running => job.startup.ready(),
                    Status::Pending => (),
                }
                proc::sleep(delay, job.deadline)?;
                delay = (delay * 2).min(Duration::from_secs(3));
            };
            receipt = Some(completed.clone());
            job.state.record_ci(job.id, Event::JobCompleted(completed.clone()))?;
            let collected = (|| -> Result<()> {
                api.call("collect", Some(&claim), json!({"path":staging.archive(),"sha256":completed.sha256}))?;
                staging.collect(job, &completed)
            })();
            if let Err(error) = collected {
                if proc::halt_of(&error).is_some() {
                    return Err(error);
                }
                eprintln!("xt: executor output unavailable: {error:#}");
                if job.results.enabled() {
                    crate::results::transport_error(job, completed.exit, error);
                }
                if completed.exit == 0 {
                    return Ok(Outcome::Exited(crate::run::CANNOT_RUN));
                }
            }
            Ok(Outcome::Exited(completed.exit))
        })();
        // Never turn a release transport error into a command exit or a
        // reason to run the command again. Recovery retains the reservation.
        let cleanup = Api::new(job.target, index, None, false)?
            .settle(&claim, receipt.as_ref(), Recovery::Cancel)
            .and_then(|secs| job.state.record_ci(job.id, Event::Confirm(secs)));
        if let Err(error) = cleanup {
            eprintln!("xt: executor cleanup pending: {error:#}");
        }
        result
    }

    fn reconcile(&self, cx: &Cx, m: &RunMeta, record: &Dispatch, recovery: Recovery) -> Result<u64> {
        let mut claim = record.executor.clone().context("missing executor claim")?;
        ensure!(record.unavailable_offers.iter().copied().eq(0..claim.offer_index), "invalid offer history");
        let api = Api::new(cx.target, claim.offer_index, None, recovery != Recovery::Cancel)?;
        if recovery == Recovery::Cancel && claim.id.is_none() {
            let (state, id) = api.inspect(&claim)?;
            if let Status::Absent(seconds) = state {
                return Ok(seconds);
            }
            let id = id.context("executor identity unconfirmed")?;
            cx.state.record_ci(&m.id, Event::JobIdentified { id: &id, submission_confirmed: false })?;
            claim.id = Some(id);
        }
        api.settle(&claim, record.output.as_ref(), recovery)
    }

    fn sweep(&self, cx: &Cx) -> Result<i32> {
        let mut owners = BTreeMap::new();
        for m in cx.state.runs()? {
            if m.target.as_deref() == Some(cx.name)
                && m.is_live()
                && cx.state.owner_alive(&m.id)
                && m.ci.as_ref().is_some_and(|r| r.verify(cx.name, cx.target).is_ok())
                && let Some(c) = cx.state.dispatch(&m.id)?.and_then(|d| d.executor)
                && let Some(id) = c.id
            {
                owners.insert(c.name, (id, c.lease));
            }
        }
        let mut observed = BTreeMap::new();
        for i in 0..=cx.target.fallback_offers.len() {
            let api = Api::new(cx.target, i, None, true)?;
            let listing = api.call("list", None, Value::Null)?;
            for (name, entry) in api.inventory(&listing)? {
                if !machine_name(&name) {
                    continue;
                }
                let active = owners.get(&name) == Some(&entry);
                *observed.entry(name).or_insert(true) &= active;
            }
        }
        let mut pending = false;
        for (name, active) in observed {
            if active {
                println!("{name}: active");
            } else {
                pending = true;
                println!("{name}: executor ownership or completion unconfirmed, left untouched");
            }
        }
        Ok(i32::from(pending))
    }
}

#[test]
fn parser_trial_executor_inventory() {
    let mut target: Target = serde_json::from_value(json!({"kind":"executor"})).unwrap();
    target.job_provider =
        Some(serde_json::from_value(json!({"account":"test","protocol":[],"runtime":"native"})).unwrap());
    let api = Api::new(&target, 0, None, false).unwrap();
    let seed = br#"{"private":true,"available":true,"destination":"desk","jobs":[{"name":"job","id":"42","account":"test","lease":"run"}]}"#;
    crate::parser_trials::exercise(seed, |bytes| {
        let Ok(v) = serde_json::from_slice::<Value>(bytes) else { return false };
        let Ok((items, dest, available)) = api.parse_report(&v) else { return false };
        assert_eq!(v["private"], true);
        assert!(identifier(&dest));
        assert_eq!(available, v["available"].as_bool());
        assert_eq!(items.len(), v["jobs"].as_array().unwrap().len());
        assert!(v["jobs"].as_array().unwrap().iter().all(|job| job["account"] == "test"));
        true
    });
}
