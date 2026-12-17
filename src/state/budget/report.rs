//! Totals come from immutable ledger entries and reservations still open.
//! Settlement writes the ledger before closing the run. Read in reverse
//! order and deduplicate to cover the crash window without double billing.
use super::super::LedgerEntry;
use super::*;
use crate::{
    config::Config,
    identity::agent::{Grant, Period, Principal},
    time,
};

#[derive(Debug, Default, Serialize)]
pub struct Row {
    #[serde(flatten)]
    pub usage: Usage,
    pub seconds: u64,
    pub billed_minutes: f64,
    pub held_minutes: f64,
    pub warm_pool_minutes: f64,
    pub warm_pool_held_minutes: f64,
    pub warm_pool_seconds: u64,
    pub unpriced_runs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monthly_limit_usd_micros: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifetime_limit_usd_micros: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifetime_usage: Option<Usage>,
}

#[derive(Debug, Serialize)]
pub struct Pending {
    run: String,
    target: String,
    provider: String,
    started_month: String,
    minutes: f64,
    warm_pool: bool,
    usd_micros: Option<u64>,
    account: Option<Account>,
    principal: Option<Principal>,
}

#[derive(Debug, Default, Serialize)]
pub struct Spending {
    version: u8,
    pub month: String,
    pub agents: BTreeMap<String, Row>,
    pub members: BTreeMap<String, Row>,
    pub teams: BTreeMap<String, Row>,
    pub targets: BTreeMap<String, Row>,
    pub providers: BTreeMap<String, Row>,
    pub pending: Vec<Pending>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    traffic: BTreeMap<String, crate::state::traffic::Traffic>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub allowances: BTreeMap<String, crate::billing::Balance>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) oracle: BTreeMap<String, crate::kind::oracle::allowance::Balance>,
    #[serde(skip)]
    lifetime: BTreeMap<String, Usage>,
}

impl Spending {
    pub fn print(&self) {
        println!("{} local ledger (USD)", self.month);
        for (kind, rows) in [
            ("agent", &self.agents),
            ("member", &self.members),
            ("team", &self.teams),
            ("target", &self.targets),
            ("provider", &self.providers),
        ] {
            for (id, row) in rows {
                let used = &row.usage;
                let label = row
                    .name
                    .as_ref()
                    .map_or_else(|| id.clone(), |name| format!("{name} ({})", id.chars().take(10).collect::<String>()));
                let limit = row
                    .monthly_limit_usd_micros
                    .map_or_else(String::new, |n| format!(", {:.6} monthly limit", n as f64 / 1e6));
                let limit = match (row.lifetime_limit_usd_micros, &row.lifetime_usage) {
                    (Some(n), Some(u)) => format!(
                        ", {:.6} of {:.6} lifetime used or reserved",
                        u.spent_usd_micros.saturating_add(u.held_usd_micros) as f64 / 1e6,
                        n as f64 / 1e6
                    ),
                    _ => limit,
                };
                let unpriced =
                    if row.unpriced_runs == 0 { String::new() } else { format!(", {} unpriced", row.unpriced_runs) };
                println!(
                    "  {kind} {label}  {} runs, {:.6} spent, {:.6} reserved{limit}{unpriced}, {} billed minutes",
                    used.runs,
                    used.spent_usd_micros as f64 / 1e6,
                    used.held_usd_micros as f64 / 1e6,
                    row.billed_minutes
                );
                if row.warm_pool_minutes > 0.0 || row.warm_pool_held_minutes > 0.0 {
                    println!(
                        "    warm pool  {} billed minutes ({}s), {} minutes reserved",
                        row.warm_pool_minutes, row.warm_pool_seconds, row.warm_pool_held_minutes
                    );
                }
            }
        }
        for (name, balance) in &self.oracle {
            balance.print(name);
        }
        for (name, traffic) in &self.traffic {
            traffic.print(name, &self.month);
        }
        for p in &self.pending {
            println!("  pending {} on {}  {} minutes", p.run, p.target, p.minutes);
        }
    }
    pub fn for_grant(&self, g: &Grant) -> Usage {
        match g.period {
            Period::Lifetime => self.lifetime.get(&g.key),
            Period::Monthly => self.agents.get(&g.key).map(|r| &r.usage),
        }
        .cloned()
        .unwrap_or_default()
    }

    fn each(
        &mut self,
        owner: Option<&Account>,
        principal: Option<&Principal>,
        target: &str,
        provider: &str,
        mut apply: impl FnMut(&mut Row),
    ) {
        apply(self.targets.entry(target.into()).or_default());
        apply(self.providers.entry(provider.into()).or_default());
        apply(self.members.entry(owner.map_or("local", |a| a.member.as_str()).into()).or_default());
        if let Some(team) = owner.and_then(|a| a.team.as_ref()) {
            apply(self.teams.entry(team.clone()).or_default());
        }
        if let Some(p) = principal {
            let agent = self.agents.entry(p.key.clone()).or_default();
            agent.name = Some(p.name.clone());
            apply(agent);
        }
    }

    fn settled(&mut self, e: &LedgerEntry, month: &str, fallback: Option<&Account>) {
        if let Some(p) = &e.principal {
            let total = self.lifetime.entry(p.key.clone()).or_default();
            total.runs += 1;
            total.spent_usd_micros = total.spent_usd_micros.saturating_add(e.usd_micros);
        }
        if month != self.month {
            return;
        }
        self.each(e.account.as_ref().or(fallback), e.principal.as_ref(), &e.target, &e.provider, |row| {
            if e.warm_pool {
                row.warm_pool_seconds = row.warm_pool_seconds.saturating_add(e.seconds);
                row.warm_pool_minutes += e.billed_minutes;
            } else {
                row.usage.runs += 1;
                row.seconds = row.seconds.saturating_add(e.seconds);
            }
            row.usage.spent_usd_micros = row.usage.spent_usd_micros.saturating_add(e.usd_micros);
            row.billed_minutes += e.billed_minutes;
            row.unpriced_runs += u64::from(e.unpriced);
        });
    }

    fn hold(&mut self, run: RunMeta, cfg: Option<&Config>, now: &str, fallback: Option<&Account>) {
        let Some(target) = run.target.as_deref() else {
            return;
        }; // excludes the group itself
        let month = time::month(run.started.unwrap_or(run.created));
        let ci = run.ci.as_ref();
        let charge = ci.and_then(|c| c.charge.as_ref()).map(|c| c.reserved);
        let principal = run.demand.principal.as_ref();
        if let Some(p) = principal {
            let total = self.lifetime.entry(p.key.clone()).or_default();
            total.runs += 1;
            total.held_usd_micros = total.held_usd_micros.saturating_add(charge.unwrap_or(0));
        }
        // Carry an unresolved obligation forward until settlement. The
        // provider receipt is always posted back to the start month.
        if month != self.month && !(self.month == now && month < self.month && ci.is_some()) {
            return;
        }
        let account = run.account.as_ref().or(fallback);
        let provider = ci
            .map(|c| c.provider.clone())
            .or_else(|| {
                run.warm_parent.as_ref()?;
                Some(cfg?.target(target).ok()?.provider_name(target))
            })
            .unwrap_or_else(|| "own".into());
        let units = ci.map_or(0.0, |c| c.units(run.limit_secs.unwrap_or_default()));
        self.each(account, principal, target, &provider, |row| {
            if run.warm_pool {
                row.warm_pool_held_minutes += units;
            } else {
                row.usage.runs += 1;
            }
            row.usage.held_usd_micros = row.usage.held_usd_micros.saturating_add(charge.unwrap_or(0));
            row.held_minutes += units;
            row.unpriced_runs += u64::from(charge.is_none() && units > 0.0);
        });
        if ci.is_some() {
            self.pending.push(Pending {
                run: run.id,
                target: target.into(),
                provider,
                warm_pool: run.warm_pool,
                started_month: month,
                minutes: units,
                usd_micros: charge,
                account: account.cloned(),
                principal: principal.cloned(),
            });
        }
    }
}

pub fn valid_month(month: &str) -> bool {
    month.len() == 7
        && month.as_bytes()[4] == b'-'
        && month.bytes().enumerate().all(|(i, b)| i == 4 || b.is_ascii_digit())
        && matches!(month[5..].parse::<u32>(), Ok(1..=12))
}

impl State {
    pub fn usage_report(&self, cfg: &Config, month: &str) -> Result<Spending> {
        let current = month == time::month(time::now_s());
        if !current {
            let mut report = self.spending(Some(cfg), month, false)?;
            report.traffic = crate::state::traffic::Month::load(self, month).totals();
            // Never project today's policy onto a historical ledger.
            for rows in [&mut report.teams, &mut report.members] {
                rows.retain(|_, r| r.usage.runs > 0 || r.warm_pool_minutes > 0.0 || r.warm_pool_held_minutes > 0.0);
                for row in rows.values_mut() {
                    row.monthly_limit_usd_micros = None;
                }
            }
            return Ok(report);
        }
        self.current_report(cfg, month, &crate::identity::Authority::open(self)?)
    }

    pub fn current_report(
        &self,
        cfg: &Config,
        month: &str,
        authority: &crate::identity::Authority,
    ) -> Result<Spending> {
        let history = authority.active_grants().any(|g| g.period == Period::Lifetime);
        let mut report = self.spending(Some(cfg), month, history)?;
        report.traffic = crate::state::traffic::Month::load(self, month).totals();
        if cfg.targets.values().any(|t| t.oracle_pool.is_some()) {
            report.oracle = crate::kind::oracle::allowance::balances(cfg, self, &self.runs()?, time::now_s())?;
        }
        if cfg.providers.values().any(|p| p.reconcile_usage) {
            report.allowances = crate::run::allowances(cfg, self)?;
        }
        for grant in authority.active_grants() {
            let usage = report.for_grant(grant);
            let row = report.agents.entry(grant.key.clone()).or_default();
            row.name = Some(grant.name.clone());
            match grant.period {
                Period::Monthly => row.monthly_limit_usd_micros = Some(grant.budget_usd_micros),
                Period::Lifetime => {
                    row.lifetime_limit_usd_micros = Some(grant.budget_usd_micros);
                    row.lifetime_usage = Some(usage);
                }
            }
        }
        Ok(report)
    }

    pub fn agent_usage_by_period(&self) -> Result<Spending> {
        self.spending(None, &time::month(time::now_s()), true)
    }

    pub fn spending(&self, cfg: Option<&Config>, month: &str, history: bool) -> Result<Spending> {
        ensure!(valid_month(month), "use a UTC month like 2026-12");
        let now = time::month(time::now_s());
        let mut out = Spending { version: 1, month: month.into(), ..Default::default() };
        let mut fallback = None;
        if let Some(cfg) = cfg {
            fallback = account(cfg, self, None)?;
            for (name, m) in &cfg.members {
                out.members.entry(name.clone()).or_default().monthly_limit_usd_micros =
                    m.budget.as_deref().map(agent::usd).transpose()?;
            }
            for (name, t) in &cfg.teams {
                out.teams.entry(name.clone()).or_default().monthly_limit_usd_micros = Some(agent::usd(&t.budget)?);
            }
        }
        let runs = self.runs()?.into_iter().filter(|m| m.state == RunState::Running).collect::<Vec<_>>();
        let mut months = BTreeSet::from([month.to_string()]);
        for m in &runs {
            if let Some(started) = m.started {
                months.insert(time::month(started));
            }
        }
        let mut settled = BTreeSet::new();
        {
            let _ledger = self.lock("ledger.lock")?;
            if history {
                for file in fs::read_dir(self.root.join("ledger"))? {
                    let path = file?.path();
                    if path.extension().is_some_and(|s| s == "jsonl") {
                        let name = path.file_stem().and_then(|s| s.to_str()).context("invalid ledger name")?;
                        ensure!(valid_month(name), "invalid ledger name {name}");
                        months.insert(name.into());
                    }
                }
            }
            for period in months {
                for e in self.read_ledger(&period)? {
                    // Rental sessions are denominated in the provider's own
                    // currency. Only their individual jobs count as runs.
                    if e.core_seconds.is_none() && settled.insert(e.run.clone()) {
                        out.settled(&e, &period, fallback.as_ref());
                    }
                }
            }
        }
        for m in runs {
            if !settled.contains(&m.id) {
                out.hold(m, cfg, &now, fallback.as_ref());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ci::Reservation;

    #[test]
    fn unresolved_ci_reduces_current_headroom_until_settled_in_its_start_month() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::at(dir.path().into()).unwrap();
        let (id, _lock) = state.reserve_run().unwrap();
        let mut run = RunMeta { id, state: RunState::Queued, ..Default::default() };
        state.create_run(&run).unwrap();
        let ci: Reservation = serde_json::from_value(serde_json::json!({
            "minimum_minutes": 3, "rate": 2.0, "provider": "pool", "destination": "original",
            "charge": {"price": 200000, "included": 1.0, "reserved": 1800000}
        }))
        .unwrap();
        state
            .transition(&mut run, RunState::Running, |r| {
                r.started = Some(1);
                r.limit_secs = Some(300);
                r.ci = Some(ci.clone());
                r.target = Some("build".into());
                r.account = Some(Account { member: "matt".into(), team: Some("tools".into()) });
                r.demand.principal =
                    Some(Principal { name: "test".into(), key: "key".into(), issuer: "device".into() });
                Ok(())
            })
            .unwrap();
        let current = || state.agent_usage_by_period().unwrap();
        let report = current();
        assert_eq!(report.pending[0].started_month, "1970-01");
        assert_eq!(report.agents["key"].usage.held_usd_micros, 1_800_000);
        assert_eq!(report.members["matt"].held_minutes, 10.0);
        assert_eq!(report.teams["tools"].usage.held_usd_micros, 1_800_000);
        assert_eq!(report.lifetime["key"].runs, 1);
        // Simulate a crash after posting the receipt but before marking the run terminal.
        state.settle_ci(&run, &ci, 5).unwrap();
        let report = current();
        assert!(report.pending.is_empty() && report.members.is_empty() && report.agents.is_empty());
        assert_eq!(report.lifetime["key"].spent_usd_micros, 1_000_000);
        assert_eq!(report.lifetime["key"].held_usd_micros, 0);
        let history = state.spending(None, "1970-01", false).unwrap();
        assert_eq!(history.teams["tools"].usage.spent_usd_micros, 1_000_000);
        assert_eq!(history.providers["pool"].billed_minutes, 6.0);
        assert_eq!(history.targets["build"].usage.runs, 1);
    }
}
