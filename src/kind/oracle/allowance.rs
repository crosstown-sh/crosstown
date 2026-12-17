//! Independent resource allowances, shared by all Oracle targets in one tenancy.
//! The ledger remains gross, so changing plans never rewrites historical costs.
mod usage;
pub(crate) use usage::refresh;
#[cfg(test)]
mod tests;

use super::{Session, Shape};
use crate::{
    config::{Config, Kind, Target},
    state::{RunMeta, RunState, State},
    time,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    #[serde(default)]
    ocpu_hours: f64,
    #[serde(default)]
    gb_hours: f64,
    ocpu_sku: String,
    memory_sku: String,
    /// Conservative reserve for external work still in the reporting window.
    #[serde(default)]
    unreported: Hours,
}

pub(crate) fn bind(cfg: &mut Config) -> Result<()> {
    let mut policies = BTreeMap::new();
    for (name, t) in &cfg.targets {
        let Some(plan) = &t.oracle_allowance else { continue };
        ensure!(t.kind == Kind::Oracle, "target {name}: oracle_allowance needs an Oracle target");
        ensure!(plan.limit().valid() && plan.unreported.valid(), "target {name}: invalid allowance");
        ensure!(
            plan.ocpu_sku != plan.memory_sku
                && [&plan.ocpu_sku, &plan.memory_sku].iter().all(|v| !v.is_empty()
                    && v.len() <= 64
                    && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
            "target {name}: distinct CPU and memory SKUs required"
        );
        let key = t.tenancy.as_ref().context("missing tenancy")?.clone();
        let other = policies.entry(key).or_insert_with(|| plan.clone());
        ensure!(other == plan, "conflicting Oracle allowances for a tenancy");
    }
    let mut pools = BTreeMap::new();
    let mut instances = BTreeSet::new();
    for (name, t) in &mut cfg.targets {
        if t.kind != Kind::Oracle {
            continue;
        }
        let key = t.tenancy.as_ref().context("missing tenancy")?.clone();
        let Some(plan) = policies.get(&key) else { continue };
        ensure!(
            !t.is_own() && t.included_minutes.is_none(),
            "Oracle allowances require a rented target and a hard budget"
        );
        let prices = (t.budget, t.core_hour, t.gb_hour, t.currency.clone(), t.api_url.clone());
        let (pool, terms) = pools.entry(key).or_insert_with(|| (name.clone(), prices.clone()));
        ensure!(*terms == prices, "Oracle budget, currency, endpoint and rates must agree within a tenancy");
        ensure!(instances.insert(t.instance.clone()), "duplicate Oracle instance for {name}");
        t.oracle_pool = Some(pool.clone());
        t.oracle_allowance = Some(plan.clone());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Hours {
    ocpu_hours: f64,
    gb_hours: f64,
}
impl Plan {
    fn limit(&self) -> Hours {
        Hours { ocpu_hours: self.ocpu_hours, gb_hours: self.gb_hours }
    }
}
impl Hours {
    fn valid(self) -> bool {
        [self.ocpu_hours, self.gb_hours].into_iter().all(|v| v.is_finite() && v >= 0.0)
    }
    fn max(self, b: Self) -> Self {
        Self { ocpu_hours: self.ocpu_hours.max(b.ocpu_hours), gb_hours: self.gb_hours.max(b.gb_hours) }
    }
    fn min(self, b: Self) -> Self {
        Self { ocpu_hours: self.ocpu_hours.min(b.ocpu_hours), gb_hours: self.gb_hours.min(b.gb_hours) }
    }
    fn minus(self, b: Self) -> Self {
        Self { ocpu_hours: (self.ocpu_hours - b.ocpu_hours).max(0.), gb_hours: (self.gb_hours - b.gb_hours).max(0.) }
    }
    fn price(self, rate: Self) -> f64 {
        self.ocpu_hours * rate.ocpu_hours + self.gb_hours * rate.gb_hours
    }
    fn at(shape: Shape, seconds: u64) -> Self {
        Self { ocpu_hours: shape.ocpus * seconds as f64 / 3600., gb_hours: shape.memory_gbs * seconds as f64 / 3600. }
    }
    pub fn worst(t: &Target, seconds: u64) -> Self {
        t.shapes.iter().fold(Self::default(), |a, s| a.max(Self::at(*s, seconds)))
    }
}
impl std::ops::Add for Hours {
    type Output = Self;
    fn add(self, b: Self) -> Self {
        Self { ocpu_hours: self.ocpu_hours + b.ocpu_hours, gb_hours: self.gb_hours + b.gb_hours }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Balance {
    pub currency: String,
    pub budget: f64,
    pub observed: Option<u64>,
    pub source: &'static str,
    pub local: Hours,
    pub reported: Hours,
    pub outside: Hours,
    pub usage: Hours,
    pub allowance: Hours,
    pub free_used: Hours,
    pub gross: f64,
    pub estimated_charge: f64,
    pub reserved: Hours,
    pub held: f64,
    pub remaining: f64,
    #[serde(skip)]
    rate: Hours,
    #[serde(skip)]
    fixed: f64,
}
impl Balance {
    fn charge(&self, h: Hours) -> f64 {
        let free = if self.source == "usage_api" { self.allowance } else { Hours::default() };
        self.fixed + h.minus(free).price(self.rate)
    }
    pub fn cost(&self, h: Hours, idle: bool) -> f64 {
        let base = if idle { self.usage } else { self.usage + self.reserved };
        (self.charge(base + h) - self.charge(base)).max(0.)
    }
    pub fn reserve(&mut self, h: Hours) {
        self.reserved = self.reserved + h;
        let upper = self.charge(self.usage + self.reserved);
        self.held = (upper - self.estimated_charge).max(0.);
        self.remaining = (self.budget - upper).max(0.);
    }
    pub fn print(&self, pool: &str) {
        let free = self.free_used;
        if let Some(at) = self.observed {
            println!(
                "  Oracle reading {:.2} OCPU-h, {:.2} GB-h ({}s ago)  local {:.2} OCPU-h, {:.2} GB-h",
                self.reported.ocpu_hours,
                self.reported.gb_hours,
                time::now_s().saturating_sub(at),
                self.local.ocpu_hours,
                self.local.gb_hours
            );
        }
        println!(
            "  {pool} compute  {:.2} OCPU-h, {:.2} GB-h ({:.2} OCPU-h, {:.2} GB-h outside)",
            self.usage.ocpu_hours, self.usage.gb_hours, self.outside.ocpu_hours, self.outside.gb_hours
        );
        println!(
            "  gross {:.4} {}  free used {:.2}/{:.2} OCPU-h, {:.2}/{:.2} GB-h  {}",
            self.gross,
            self.currency,
            free.ocpu_hours,
            self.allowance.ocpu_hours,
            free.gb_hours,
            self.allowance.gb_hours,
            if self.source == "usage_api" {
                "Oracle usage + local records"
            } else {
                "list price fallback (no current complete usage report)"
            }
        );
        println!(
            "  estimated charge {:.4} {}  held {:.4} {}  remaining {:.4} of {:.2} {}",
            self.estimated_charge, self.currency, self.held, self.currency, self.remaining, self.budget, self.currency
        );
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Quote {
    pub balance: Balance,
    pub shape: Shape,
}
impl Quote {
    pub fn new(t: &Target, balance: Balance) -> Self {
        let h = Hours::worst(t, 3600);
        Self { balance, shape: Shape { ocpus: h.ocpu_hours, memory_gbs: h.gb_hours } }
    }
    pub fn units(&self, seconds: u64) -> Hours {
        Hours::at(self.shape, seconds)
    }
}

fn session(state: &State, name: &str) -> Result<Option<Session>> {
    match std::fs::read(super::session_path(state, name)) {
        Ok(raw) => {
            let s: Session = serde_json::from_slice(&raw)?;
            ensure!(
                s.started <= s.bound
                    && s.ocpus > 0.0
                    && s.memory_gbs > 0.0
                    && s.ocpus.is_finite()
                    && s.memory_gbs.is_finite(),
                "invalid open Oracle session"
            );
            Ok(Some(s))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn balances(cfg: &Config, state: &State, runs: &[RunMeta], now: u64) -> Result<BTreeMap<String, Balance>> {
    let mut map = BTreeMap::new();
    for (name, t) in &cfg.targets {
        if t.oracle_pool.as_ref() == Some(name) {
            map.insert(name.clone(), balance(cfg, state, runs, now, name, None)?);
        }
    }
    Ok(map)
}

fn balance(
    cfg: &Config,
    state: &State,
    runs: &[RunMeta],
    now: u64,
    pool: &str,
    replacement: Option<(&str, &Session)>,
) -> Result<Balance> {
    let t = cfg.target(pool)?;
    let plan = t.oracle_allowance.as_ref().context("missing allowance")?;
    let rate = Hours { ocpu_hours: t.core_hour.unwrap_or_default(), gb_hours: t.gb_hour.unwrap_or_default() };
    let month = time::month(now);
    let start = month_start(now);
    let mut snapshot = usage::Snapshot::load(state, t, &month)?;
    let mut reliable = snapshot.fresh(now);
    let reported = snapshot.high.values().fold(Hours::default(), |sum, h| sum + *h);
    let mut local = Hours::default();
    let mut used = Hours::default();
    let mut reserved = plan.unreported;
    let mut fixed = 0.0;
    // One read of both files under the same lock as closing a session.
    let _guard = state.lock("machines/compute.lock")?;
    let ledger = state.ledger(&month)?;
    for (name, target) in cfg.targets.iter().filter(|(_, t)| t.oracle_pool.as_deref() == Some(pool)) {
        let mut recorded = Hours::default();
        for entry in ledger.iter().filter(|row| &row.target == name) {
            ensure!(entry.billed_minutes.is_finite() && entry.billed_minutes >= 0., "invalid session cost");
            match (entry.core_seconds, entry.gb_seconds) {
                (Some(cpu), Some(mem)) => {
                    let h = Hours { ocpu_hours: cpu / 3600., gb_hours: mem / 3600. };
                    ensure!(h.valid(), "invalid session usage");
                    recorded = recorded + h;
                    // Older clients computed the same gross cost in minutes.
                    // Preserve a genuine price increase, not division roundoff.
                    let extra = entry.billed_minutes - h.price(rate);
                    if extra > 8. * f64::EPSILON * entry.billed_minutes {
                        fixed += extra;
                    }
                }
                _ if entry.billed_minutes > 0. => {
                    reliable = false;
                    fixed += entry.billed_minutes;
                }
                _ => (),
            }
        }
        let active = match replacement {
            Some((id, s)) if id == name => Some(s.clone()),
            _ => session(state, name)?,
        };
        let mut covered = None;
        if let Some(s) = active.as_ref().filter(|s| s.may_have_run) {
            let began = s.started.max(start);
            let accrued = s.bound.min(now);
            recorded = recorded + Hours::at(s.shape(), accrued.saturating_sub(began));
            reserved = reserved + Hours::at(s.shape(), s.bound.saturating_sub(now.max(began)));
            covered = s.holder.as_deref().or(Some(&s.id));
        }
        for m in runs.iter().filter(|m| m.state == RunState::Running && m.target.as_ref() == Some(name)) {
            // An uncommitted launch already owns a slot. Count it even before
            // the first machine call. A dead caller cannot launch a new VM.
            if covered != Some(&m.id) && !state.owner_gone(&m.id).unwrap_or(false) {
                reserved = reserved + Hours::worst(target, m.limit_secs.context("missing Oracle reservation")?);
            }
        }
        let id = usage::resource(target.instance.as_deref().context("missing instance")?);
        let reported = snapshot.high.remove(&id).unwrap_or_default();
        local = local + recorded;
        let extra = snapshot.extra.remove(&id).unwrap_or_default();
        used = used + (recorded + extra).max(reported);
    }
    for reported in snapshot.high.values() {
        used = used + *reported
    }
    let mut b = Balance {
        currency: t.currency.clone().unwrap_or_default(),
        budget: t.allowance(),
        observed: snapshot.observed,
        source: if reliable { "usage_api" } else { "list_price" },
        local,
        reported,
        outside: used.minus(local),
        usage: used,
        allowance: plan.limit(),
        free_used: if reliable { used.min(plan.limit()) } else { Hours::default() },
        gross: fixed + used.price(rate),
        estimated_charge: 0.,
        reserved: Hours::default(),
        held: 0.,
        remaining: 0.,
        rate,
        fixed,
    };
    b.estimated_charge = b.charge(used);
    b.reserve(reserved);
    ensure!(b.gross.is_finite() && b.held.is_finite() && b.estimated_charge.is_finite(), "invalid Oracle costs");
    Ok(b)
}

pub(super) fn month_start(now: u64) -> u64 {
    now / 86400 * 86400 - u64::from(time::civil(now).2 - 1) * 86400
}
pub(super) fn next_month(now: u64) -> u64 {
    let start = month_start(now);
    month_start(start + 32 * 86400)
}

// Re-evaluate under the queue lock with the actual shape, after any
// asynchronous API work. No provider request runs inside this section.
pub(super) fn commit(state: &State, name: &str, t: &Target, s: &Session) -> Result<()> {
    let Some(pool) = &t.oracle_pool else { return super::write_session(state, name, s) };
    let cfg = Config::load()?;
    let target = cfg.target(name)?;
    ensure!(
        target.oracle_pool.as_ref() == Some(pool)
            && t.tenancy == target.tenancy
            && t.instance == target.instance
            && t.oracle_allowance == target.oracle_allowance
            && t.budget == target.budget
            && t.core_hour == target.core_hour
            && t.gb_hour == target.gb_hour,
        "Oracle spending configuration changed"
    );
    let _queue = state.queue_lock()?;
    let runs = state.runs()?;
    let now = time::now_s();
    let b = balance(&cfg, state, &runs, now, pool, Some((name, s)))?;
    ensure!(b.estimated_charge + b.held <= b.budget, "Oracle session would exceed the monthly budget");
    if s.bound > next_month(now) {
        // Tomorrow's new month has no current Usage API reading. Never
        // promise free hours on the far side of a billing boundary.
        let next = balance(&cfg, state, &runs, next_month(now), pool, Some((name, s)))?;
        ensure!(next.estimated_charge + next.held <= next.budget, "Oracle session would exceed next month's budget");
    }
    super::write_session(state, name, s)
}
