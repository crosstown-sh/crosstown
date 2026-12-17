//! Provider evidence is collected outside queue.lock. Admission reads only
//! the atomic, account-scoped monthly snapshot and the local ledger.
use crate::{
    config::{Config, Target},
    identity::agent::usd,
    state::{State, write_atomic},
    time,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
};

pub struct Pool<'a> {
    pub members: Vec<&'a Target>,
    pub month: String,
}

impl<'a> Pool<'a> {
    pub fn new(cfg: &'a Config, pool: &str, now: u64) -> Self {
        let members = cfg.targets.iter().filter(|(n, t)| t.provider_name(n) == pool).map(|(_, t)| t).collect();
        Self { members, month: time::month(now) }
    }
    fn key(&self, name: &str) -> Result<String> {
        let destinations: BTreeSet<_> =
            self.members.iter().map(|t| (&t.repo, &t.api_url, &t.billing, t.kind.name())).collect();
        let bytes = serde_json::to_vec(&(name, &self.month, destinations))?;
        let hash = ring::digest::digest(&ring::digest::SHA256, &bytes);
        let digest: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        Ok(format!("ledger/provider-{digest}"))
    }
}

pub fn validate(cfg: &Config) -> Result<()> {
    let mut accounts = BTreeSet::new();
    for (name, p) in &cfg.providers {
        if !p.reconcile_usage {
            continue;
        }
        let pool = Pool::new(cfg, name, 0);
        let first = pool.members.first().context("reconcile_usage needs a metered target in the pool")?;
        let account = first.billing.as_deref().context("reconcile_usage requires billing")?;
        let price = usd(first.price_per_minute.as_deref().context("reconcile_usage requires price_per_minute")?)?;
        ensure!(
            accounts.insert((first.kind.name(), account.to_ascii_lowercase())),
            "use one provider pool per billing account"
        );
        ensure!(
            p.billing.as_deref().is_none_or(|b| b == account),
            "provider {name}: billing conflicts with its targets"
        );
        for t in &pool.members {
            ensure!(
                t.kind == first.kind
                    && t.api_url == first.api_url
                    && t.billing.as_deref() == Some(account)
                    && t.price_per_minute.as_deref().map(usd).transpose()? == Some(price)
                    && t.included_minutes.is_some()
                    && t.included_minutes == first.included_minutes
                    && !t.is_own()
                    && t.kind.metered()
                    && !t.hard_cap(),
                "provider {name}: all targets must share one metered connector, endpoint, billing account, included_minutes and price_per_minute"
            );
            t.connector().check_billing(t, account, true)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Totals {
    pub runs_usd_micros: u64,
    pub outside_usd_micros: u64,
}

pub struct Bill {
    pub service: &'static str,
    pub totals: Totals,
    pub summary: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Snapshot {
    attempted: u64,
    observed: Option<u64>,
    floor: Totals,
    failed: bool,
}

impl Snapshot {
    fn read(state: &State, key: &str) -> Result<Self> {
        match fs::read(state.root.join(format!("{key}.json"))) {
            Ok(data) => Ok(serde_json::from_slice(&data).context("invalid provider usage snapshot")?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn update(&mut self, now: u64, totals: Option<Totals>) {
        self.attempted = now;
        self.failed = totals.is_none();
        if let Some(t) = totals {
            self.observed = Some(now);
            // Out-of-order or partial reports must not restore credit.
            self.floor.runs_usd_micros = self.floor.runs_usd_micros.max(t.runs_usd_micros);
            self.floor.outside_usd_micros = self.floor.outside_usd_micros.max(t.outside_usd_micros);
        }
    }
    fn balance(&self, now: u64, price: u64, limit: f64, ledger: f64, held: f64) -> Balance {
        let runs = self.floor.runs_usd_micros as f64 / price as f64;
        let outside = self.floor.outside_usd_micros as f64 / price as f64;
        let used = ledger.max(runs) + outside;
        let source = match self.observed {
            None => "ledger",
            Some(at) if !self.failed && now.checked_sub(at).is_some_and(|age| age < 120) => "bill and ledger",
            Some(_) => "last known bill and ledger",
        };
        Balance {
            source,
            observed: self.observed,
            refresh_failed: self.failed,
            limit,
            ledger,
            reported_runs: runs,
            outside,
            held,
            used,
            available: (limit - used - held).max(0.0),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Balance {
    pub source: &'static str,
    pub observed: Option<u64>,
    pub refresh_failed: bool,
    pub limit: f64,
    pub ledger: f64,
    pub reported_runs: f64,
    pub outside: f64,
    pub held: f64,
    pub used: f64,
    pub available: f64,
}

impl Balance {
    pub fn print(&self, name: &str) {
        println!(
            "  {name}: {} · {:.2} used ({:.2} local, {:.2} reported for runs, {:.2} outside), {:.2} held, {:.2} of {:.2} included minutes available{}",
            self.source,
            self.used,
            self.ledger,
            self.reported_runs,
            self.outside,
            self.held,
            self.available,
            self.limit,
            if self.refresh_failed { " (billing refresh unavailable)" } else { "" }
        );
    }
}

pub fn enabled(cfg: &Config, name: &str) -> bool {
    cfg.providers.get(name).is_some_and(|p| p.reconcile_usage)
}

/// Only configured, shared accounts have a balance to refresh.
pub(crate) fn reconciliation(cfg: &Config, target: &Target, name: &str) -> Option<(String, &'static str)> {
    if let Some(pool) = &target.oracle_pool {
        return Some((pool.clone(), "oracle"));
    }
    let provider = target.provider_name(name);
    enabled(cfg, &provider).then_some((provider, "allowances"))
}

/// One fetch per pool for simultaneous callers. Only a target already
/// eligible for this request can supply credentials for the refresh.
pub fn refresh<'a>(
    cfg: &Config,
    state: &State,
    names: impl IntoIterator<Item = &'a String>,
    force: bool,
) -> Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut summaries = vec![];
    for name in names {
        let t = cfg.target(name)?;
        if let Some(pool) = &t.oracle_pool {
            if (force || state.hold_reason(name).is_none()) && seen.insert(format!("oracle/{pool}")) {
                crate::kind::oracle::allowance::refresh(cfg, state, name, force)?;
            }
            continue;
        }
        let id = t.provider_name(name);
        if !enabled(cfg, &id) || (!force && state.hold_reason(name).is_some()) || !seen.insert(id.clone()) {
            continue;
        }
        let pool = Pool::new(cfg, &id, time::now_s());
        let key = pool.key(&id)?;
        let _guard = state.lock(&format!("{key}.lock"))?;
        let mut snap = Snapshot::read(state, &key)?;
        let now = time::now_s();
        if !force && now.checked_sub(snap.attempted).is_some_and(|age| age < if snap.failed { 15 } else { 120 }) {
            continue;
        }
        let account = t.billing.as_deref().context("missing billing account")?;
        let bill = t.connector().usage(t, account, &pool);
        snap.update(now, bill.as_ref().ok().map(|b| b.totals));
        write_atomic(&state.root.join(format!("{key}.json")), &serde_json::to_vec(&snap)?)?;
        if let Ok(b) = bill {
            summaries.push(format!("  {}'s bill for {account}: {}", b.service, b.summary));
        }
    }
    Ok(summaries)
}

pub fn balances(
    cfg: &Config,
    state: &State,
    now: u64,
    billed: &BTreeMap<String, f64>,
    held: &BTreeMap<String, f64>,
) -> Result<BTreeMap<String, Balance>> {
    let mut out = BTreeMap::new();
    for (id, p) in &cfg.providers {
        if !p.reconcile_usage {
            continue;
        }
        let pool = Pool::new(cfg, id, now);
        let t = pool.members.first().context("missing billing target")?;
        let price = usd(t.price_per_minute.as_deref().context("missing unit price")?)?;
        let snapshot = Snapshot::read(state, &pool.key(id)?)?;
        out.insert(
            id.clone(),
            snapshot.balance(
                now,
                price,
                t.allowance(),
                billed.get(id).copied().unwrap_or_default(),
                held.get(id).copied().unwrap_or_default(),
            ),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_and_out_of_order_bills_do_not_release_known_usage() {
        let mut snap = Snapshot::default();
        snap.update(100, Some(Totals { runs_usd_micros: 12000, outside_usd_micros: 6000 }));
        snap.update(110, Some(Totals { runs_usd_micros: 6000, outside_usd_micros: 12000 }));
        let exact = snap.balance(229, 6000, 6., 1., 2.);
        assert_eq!((exact.available, exact.used, exact.source), (0., 4., "bill and ledger"));
        let delayed = snap.balance(230, 6000, 9., 5., 0.);
        assert_eq!((delayed.available, delayed.used, delayed.source), (2., 7., "last known bill and ledger"));
        snap.update(240, None);
        let missing = snap.balance(241, 6000, 12., 0., 1.);
        assert_eq!(missing.available, 7.);
        assert_eq!(missing.observed, Some(110));
        assert!(missing.refresh_failed);
    }
    #[test]
    fn monthly_usage_is_scoped_to_a_pool_account_endpoint_and_set_of_runs_repositories() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::at(tmp.path().into()).unwrap();
        let source = "[providers.github]\nbilling='org:o'\nreconcile_usage=true\n[targets.gh]\nkind='github'\nrepo='o/r'\nruns_on='runner'\nincluded_minutes=30\nprice_per_minute='0.006usd'";
        let cfg = Config::parse(source).unwrap();
        let key = Pool::new(&cfg, "github", 0).key("github").unwrap();
        let mut snap = Snapshot::default();
        snap.update(1, Some(Totals { runs_usd_micros: 12000, outside_usd_micros: 6000 }));
        write_atomic(&state.root.join(format!("{key}.json")), &serde_json::to_vec(&snap).unwrap()).unwrap();
        let get = |cfg: &Config, now| {
            balances(cfg, &state, now, &BTreeMap::new(), &BTreeMap::new()).unwrap()["github"].available
        };
        assert_eq!(get(&cfg, 31 * 86400 - 1), 27.0);
        assert_eq!(get(&cfg, 31 * 86400), 30.0);
        for text in [
            source.replace("org:o", "user:o"),
            source.replace("o/r", "o/other"),
            format!("{source}\napi_url='https://example.invalid'"),
        ] {
            assert_eq!(get(&Config::parse(&text).unwrap(), 2), 30.0);
        }
        let mismatch = format!(
            "{source}\n[targets.second]\nkind='github'\nrepo='o/r'\nruns_on='another'\nincluded_minutes=60\nprice_per_minute='0.006usd'"
        );
        assert!(Config::parse(&mismatch).is_err());
    }
}
