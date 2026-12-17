//! A check is a dated observation of one configuration, never a routing grant.
//! Only a member may run a connector. Agents may request a check and read
//! the last redacted result for a target already visible to them.
use crate::{
    config::{self, Config, Target},
    connector::{CheckIssue, Cx},
    identity::{self, Authority, agent},
    ops,
    state::{State, write_atomic},
    time,
};
use anyhow::{Context, Result, ensure};
use clap::Args;
use ring::digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

#[derive(Args)]
pub struct Check {
    /// Configured target name
    target: String,
    /// Ask a member to run this check from Connections
    #[arg(long)]
    pub request: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Serialize, Deserialize)]
struct Record {
    binding: String,
    at: u64,
    passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issue: Option<CheckIssue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    offer_available: Vec<Option<bool>>,
    generation: u64,
}

#[derive(Serialize, Deserialize)]
struct Request {
    target: String,
    binding: String,
    generation: u64,
    expires: u64,
}

pub(crate) struct Destination<'a> {
    pub name: &'a str,
    pub target: &'a Target,
    pub binding: String,
    pub generation: u64,
    path: PathBuf,
    record: Option<Record>,
}

impl<'a> Destination<'a> {
    pub fn new(cfg: &'a Config, raw: &toml::Table, state: &State, name: &'a str) -> Result<Self> {
        ensure!(config::valid_name(name) && !matches!(name, "." | ".."), "invalid target name");
        let target = cfg.target(name)?;
        let section = |table: &str, k: &str| raw.get(table).and_then(|t| t.get(k));
        let bytes = serde_json::to_vec(&(
            std::path::absolute(&cfg.path)?,
            name,
            section("targets", name),
            section("providers", target.provider_key()),
        ))?;
        let binding = identity::hex(digest::digest(&digest::SHA256, &bytes).as_ref());
        let path = state.root.join(format!("checked-{name}.json"));
        let record = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Record>(&b).ok());
        let generation = record.as_ref().map_or(0, |r| r.generation);
        Ok(Self { name, target, binding, generation, path, record })
    }

    fn result(&self, record: &Record) -> Value {
        let connector = self.target.connector();
        let issue = record.issue.filter(|_| !record.passed);
        let hint = (!record.passed).then(|| issue.map_or_else(|| connector.connection_help(), CheckIssue::hint));
        let mut result = json!({"version":1,"target":self.name,"checked_at":record.at,"passed":record.passed,
            "scope":connector.connection_scope(), "issue":issue, "hint":hint});
        if record.passed && !record.offer_available.is_empty() {
            result["offer_available"] = json!(record.offer_available);
        }
        result
    }

    pub fn last(&self) -> Option<Value> {
        self.record.as_ref().filter(|r| r.binding == self.binding && r.at <= time::now_s()).map(|r| self.result(r))
    }

    pub fn run(&self, cfg: &Config, state: &State) -> Result<Value> {
        ensure!(!agent::present(), "connection checks require a member");
        let t = self.target;
        // Full inventory exercises the actual worker and helper selection.
        // Do not settle sessions, start machines or submit a test job.
        let check = if t.shares_host_resources() || t.owned_worker() {
            let _lock =
                state.try_lock(&format!("capacity/{}.lock", self.name))?.context("inventory check in progress")?;
            ops::inspect(cfg, state, self.name).map(|_| Vec::new())
        } else {
            t.connector().check_with_capacity(&Cx { name: self.name, target: t, state })
        };
        let (offer_available, error) = match check {
            Ok(signals) => (signals, None),
            Err(e) => (vec![], Some(e)),
        };
        let at = time::now_s();
        let record = Record {
            binding: self.binding.clone(),
            at,
            passed: error.is_none(),
            offer_available,
            issue: error.and_then(|e| {
                if e.is::<crate::kind::ssh::NoHelper>() {
                    Some(CheckIssue::WorkerUnavailable)
                } else if e.is::<crate::kind::ssh::Unreachable>() {
                    Some(CheckIssue::WorkerUnreachable)
                } else {
                    e.downcast::<CheckIssue>().ok()
                }
            }),
            generation: self.generation.checked_add(1).context("check counter overflow")?,
        };
        write_atomic(&self.path, &serde_json::to_vec(&record)?)?;
        Ok(self.result(&record))
    }

    fn request(&self, state: &State, key: &str) -> Result<Value> {
        let expires = time::now_s() + 3600;
        let item =
            Request { target: self.name.into(), binding: self.binding.clone(), generation: self.generation, expires };
        write_atomic(&state.root.join(format!("check-request-{key}.json")), &serde_json::to_vec(&item)?)?;
        Ok(json!({"version":1,"status":"pending_review","target":self.name,"expires":expires}))
    }
}

pub(crate) fn requested(state: &State, cfg: &Config, raw: &toml::Table) -> Result<Vec<Value>> {
    let auth = Authority::open(state)?;
    let mut callers = vec![("member", "Local client")];
    callers.extend(auth.active_grants().map(|g| (g.key.as_str(), g.name.as_str())));
    let mut requests = vec![];
    for (key, from) in callers {
        let Ok(bytes) = fs::read(state.root.join(format!("check-request-{key}.json"))) else { continue };
        let Ok(r) = serde_json::from_slice::<Request>(&bytes) else { continue };
        if r.expires <= time::now_s() {
            continue;
        }
        let Ok(d) = Destination::new(cfg, raw, state, &r.target) else { continue };
        if r.binding == d.binding && r.generation == d.generation {
            requests.push(json!({"target":r.target,"from":from,"expires":r.expires}));
        }
    }
    Ok(requests)
}

pub fn command(args: Check) -> Result<i32> {
    let state = State::open()?;
    let grant = agent::current(&state)?;
    ensure!(args.request || grant.is_none(), "agent credentials may only request a check");
    let name = &args.target;
    ensure!(config::valid_name(name) && !matches!(name.as_str(), "." | ".."), "invalid target name");
    let _lock = state.try_lock(&format!("checked-{name}.lock"))?.context("check in progress")?;
    let path = config::config_path();
    let raw = fs::read_to_string(&path)?;
    let mut cfg = Config::parse(&raw)?;
    cfg.path = path;
    if grant.is_some() {
        ensure!(ops::target_report(&cfg, &state, &[])?.iter().any(|r| r["name"] == *name), "target unavailable");
    }
    let dest = Destination::new(&cfg, &toml::from_str(&raw)?, &state, name)?;
    let receipt = if args.request {
        dest.request(&state, grant.as_ref().map_or("member", |g| g.key.as_str()))?
    } else {
        dest.run(&cfg, &state)?
    };
    let failed = receipt["passed"] == false;
    if args.json {
        println!("{receipt}");
    } else if args.request {
        println!("Open xt ui --connections to review the check for {name}.");
    } else {
        println!(
            "{name} · {} · {}",
            dest.target.connector().connection_scope(),
            if failed { "Failed" } else { "Passed" }
        );
        print_capacity(&receipt);
    }
    if failed && !args.json {
        println!("{}", receipt["hint"].as_str().unwrap_or_default());
    }
    Ok(i32::from(failed))
}

pub(super) fn print_capacity(result: &Value) {
    if let Some(signals) = result["offer_available"].as_array() {
        for (i, signal) in signals.iter().enumerate() {
            let capacity = match signal.as_bool() {
                Some(true) => "available",
                Some(false) => "full",
                None => "capacity not reported",
            };
            println!("  Offer {} · {capacity} at check time", i + 1);
        }
    }
}
