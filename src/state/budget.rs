//! Provider budgets use integer millionths of a dollar. Freeze price and
//! included minutes at admission, then settle from the provider receipt.
use super::{RunMeta, RunState, State};
use crate::{identity::agent, route::TargetView};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

#[derive(Debug, Clone, Default, Serialize)]
pub struct Usage {
    pub runs: u64,
    pub spent_usd_micros: u64,
    pub held_usd_micros: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Charge {
    included: f64,
    price: u64,
    pub reserved: u64,
}

impl Charge {
    pub(crate) fn quote(included: f64, price: u64, units: f64) -> Self {
        let mut charge = Self { included, price, reserved: 0 };
        charge.reserved = charge.cost(units);
        charge
    }
    fn cost(&self, units: f64) -> u64 {
        ((units - self.included).max(0.0) * self.price as f64).ceil() as u64
    }
    pub fn actual(&self, units: f64) -> u64 {
        self.cost(units)
    }
}

mod policy;
mod report;
pub use policy::{Account, Limit, Member, Team, account, validate};
pub use report::{Spending, valid_month};

impl State {
    /// The queue lock covers both this decision and claiming the slot. No
    /// second client may use the same remaining budget in between.
    pub fn authorize_claim(
        &self,
        meta: &RunMeta,
        cfg: &crate::config::Config,
        view: &TargetView,
        ticket: &super::Ticket,
    ) -> Result<(Option<Charge>, Vec<Limit>)> {
        let t = cfg.target(&view.name)?;
        let grant = agent::current(self)?;
        if let Some(g) = &grant {
            agent::verify_request(self, ticket, g)?;
            ensure!(Some(g.principal()) == meta.demand.principal && g.allows(&view.name), "outside agent grant");
            if t.kind.metered() {
                ensure!(agent::issuing_device(self, g)?, "Provider budgets must be managed on the issuing device");
                ensure!(!t.is_own(), "cannot verify provider rate");
            } else {
                ensure!(t.is_own() && t.kind != crate::config::Kind::Oracle, "unsupported agent billing");
            }
        } else {
            ensure!(meta.demand.principal.is_none(), "missing agent identity");
        }
        if !t.kind.metered() || t.is_own() {
            return Ok((None, vec![]));
        }
        let units = view.need(ticket.timeout_secs);
        let included = view.minutes_left.unwrap_or(0.0).max(0.0);
        ensure!(
            t.rate().is_finite() && t.rate() > 0.0 && units.is_finite() && included.is_finite(),
            "cannot verify provider rate or minutes"
        );
        ensure!(!t.included_only() || units <= included, "provider requires included minutes");
        if units > included && !cfg.members.is_empty() {
            ensure!(meta.account.is_some(), "no member configured for this billing device");
        }
        let price = view.policy.price_usd_micros.unwrap_or_default();
        if units > included && price == 0 {
            ensure!(grant.is_none(), "agent needs a provider price_per_minute before spending");
            ensure!(meta.account.is_none(), "member needs a provider price_per_minute before spending");
            return Ok((None, vec![]));
        }
        let charge = Charge::quote(included, price, units);
        let limits = if charge.reserved > 0 && (grant.is_some() || meta.account.is_some()) {
            let month = crate::time::month(crate::time::now_s());
            let history = grant.as_ref().is_some_and(|g| g.period == agent::Period::Lifetime);
            let report = self.spending(Some(cfg), &month, history)?;
            policy::exceeded(&report, meta.account.as_ref(), grant.as_ref(), charge.reserved)
        } else {
            vec![]
        };
        Ok((Some(charge), limits))
    }
}
