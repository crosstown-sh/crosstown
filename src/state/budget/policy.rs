//! Local budget membership is resolved once and recorded with the run.
//! Rosters authorize keys. A TOML template only supplies defaults at issue.
use super::*;
use crate::{
    config::{self, Config},
    identity,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    devices: Vec<String>,
    pub team: Option<String>,
    pub budget: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Team {
    pub budget: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Account {
    pub member: String,
    pub team: Option<String>,
}

pub fn validate(cfg: &Config) -> Result<()> {
    let mut devices = BTreeSet::new();
    for (name, t) in &cfg.teams {
        ensure!(config::valid_name(name), "invalid team {name:?}");
        agent::usd(&t.budget).with_context(|| format!("team {name} budget"))?;
        ensure!(cfg.members.values().any(|m| m.team.as_ref() == Some(name)), "team {name} has no members");
    }
    for (name, m) in &cfg.members {
        ensure!(config::valid_name(name) && !m.devices.is_empty(), "member {name:?} needs a valid name and devices");
        if let Some(team) = &m.team {
            ensure!(cfg.teams.contains_key(team), "member {name} has unknown team {team}");
        }
        if let Some(budget) = &m.budget {
            agent::usd(budget).with_context(|| format!("member {name} budget"))?;
        }
        for device in &m.devices {
            if device != "local" {
                identity::verifying_key(device).with_context(|| format!("invalid device for member {name}"))?;
            }
            ensure!(devices.insert(device), "device {device} belongs to multiple members");
        }
    }
    for (name, t) in &cfg.agents {
        ensure!(
            config::valid_name(name) && name.len() < 64 && !t.targets.is_empty(),
            "invalid agent template {name:?}"
        );
        for target in &t.targets {
            cfg.resolve(target)?;
        }
        ensure!(t.secrets.iter().all(|k| config::valid_env_name(k) && k != "XT_KEY"), "invalid agent template secret");
        agent::usd(&t.budget).with_context(|| format!("agent {name} budget"))?;
    }
    Ok(())
}

pub fn account(cfg: &Config, state: &State, issuer: Option<&str>) -> Result<Option<Account>> {
    if cfg.members.is_empty() {
        return Ok(None);
    }
    let local = identity::device_id(state)?;
    let device = issuer.or(local.as_deref());
    let mut account = None;
    for (name, m) in &cfg.members {
        if m.devices.iter().any(|d| Some(d.as_str()) == device || (d == "local" && local.as_deref() == device)) {
            ensure!(account.is_none(), "the current device belongs to multiple members");
            account = Some(Account { member: name.clone(), team: m.team.clone() });
        }
    }
    Ok(account)
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Limit {
    pub scope: String,
    pub name: String,
    pub period: agent::Period,
    pub limit_usd_micros: u64,
    pub remaining_usd_micros: u64,
}

pub fn exceeded(report: &Spending, who: Option<&Account>, grant: Option<&agent::Grant>, reserved: u64) -> Vec<Limit> {
    let mut limits = Vec::new();
    let mut check = |scope: &str, name: &str, period, limit: u64, usage: &Usage| {
        let remaining = limit.saturating_sub(usage.spent_usd_micros).saturating_sub(usage.held_usd_micros);
        if reserved > remaining {
            limits.push(Limit {
                scope: scope.into(),
                name: name.into(),
                period,
                limit_usd_micros: limit,
                remaining_usd_micros: remaining,
            });
        }
    };
    if let Some(g) = grant {
        check("agent", &g.name, g.period, g.budget_usd_micros, &report.for_grant(g));
    }
    if let Some(a) = who {
        for (scope, name, rows) in
            [("member", Some(&a.member), &report.members), ("team", a.team.as_ref(), &report.teams)]
        {
            if let Some(name) = name
                && let Some(row) = rows.get(name)
                && let Some(limit) = row.monthly_limit_usd_micros
            {
                check(scope, name, agent::Period::Monthly, limit, &row.usage);
            }
        }
    }
    limits
}
