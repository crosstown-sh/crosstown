//! Which waiting request goes where. A pure function of the state, so every xt
//! process that computes it under the queue lock gets the same answer.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

use crate::admission::{Claim, Demand, Fit, Machine};

#[derive(Default, Debug, Clone)]
pub struct Policy {
    pub(crate) oracle: Option<crate::kind::oracle::allowance::Quote>,
    pub(crate) rentals: BTreeMap<u32, crate::external::pool::Ready>,
    // Recomputed per waiter and removed from projected capacity on assignment.
    pub(crate) borrowed: Option<u32>,
    pub toolchains: bool,
    pub balance: Option<crate::billing::Balance>,
    pub startup: Option<crate::placement::startup::Estimate>,
    pub price_usd_micros: Option<u64>,
    pub included_only: bool,
    pub tags: Vec<String>,
    pub timing: BTreeMap<String, crate::placement::Estimate>,
    pub free: BTreeSet<u32>,
    pub last: BTreeMap<u32, (String, Option<String>, u64)>,
    pub machine: Option<Machine>,
    pub probe_error: Option<String>,
    pub probe_required: bool,
    pub unsupported: bool,
    pub unreachable: bool,
    pub recovering: BTreeSet<String>,
    pub agent_wait_us: u64,
    pub held: bool,
    pub local: bool,
    pub(crate) worker: Option<BTreeMap<String, crate::worker_queue::Status>>,
}

#[derive(Debug, Clone)]
pub struct TargetView {
    pub policy: Policy,
    pub name: String,
    /// Runs it can start now (0 when full or held).
    pub room: u32,
    pub own: bool,
    pub persistent: bool,
    /// Whose included minutes it uses (targets of one provider share them).
    pub pool: String,
    /// Included minutes left this month, less what runs in flight may still bill;
    /// None for your own machines.
    pub minutes_left: Option<f64>,
    /// Included minutes left this month by the ledger alone, as if nothing were running.
    pub minutes_left_idle: Option<f64>,
    /// Included minutes one minute of its runner uses.
    pub minute_rate: f64,
    pub minimum_minutes: u32,
    /// A provider's runner: the longest its job may run. A run's job has a limit, set
    /// from its timeout, else this. None for machines of your own or not a provider's.
    pub job_max_secs: Option<u64>,
    /// What a job bills beyond its command (a provider's steps; a rented machine's
    /// start, linger and stop).
    pub steps_secs: u64,
    /// Its allowance is a budget no run may pass, paid or not.
    pub hard_cap: bool,
    /// The budget's currency, when the allowance is money rather than minutes.
    pub currency: Option<String>,
    pub priority: i64,
    /// Workspaces it has run before.
    pub warm: BTreeSet<String>,
}

impl TargetView {
    /// The included minutes a run with this timeout may use here: its job's limit,
    /// at this runner's rate. Nothing for your own machines.
    pub fn need(&self, timeout_secs: Option<u64>) -> f64 {
        if self.own || self.policy.borrowed.is_some() {
            return 0.0;
        }
        if let Some((quote, units)) = self.oracle_units(timeout_secs) {
            return quote.balance.cost(units, false);
        }
        let limit = match self.job_max_secs {
            Some(max) => Some(crate::kind::job_limit_secs(max, timeout_secs, self.steps_secs)),
            None => timeout_secs,
        };
        limit.map_or(0.0, |s| s.div_ceil(60).max(self.minimum_minutes.into()) as f64 * self.minute_rate)
    }

    pub(crate) fn oracle_units(
        &self,
        timeout: Option<u64>,
    ) -> Option<(&crate::kind::oracle::allowance::Quote, crate::kind::oracle::allowance::Hours)> {
        let quote = self.policy.oracle.as_ref()?;
        let seconds = crate::kind::job_limit_secs(self.job_max_secs?, timeout, self.steps_secs);
        Some((quote, quote.units(seconds)))
    }

    fn idle_need(&self, timeout: Option<u64>) -> f64 {
        self.oracle_units(timeout).map_or_else(|| self.need(timeout), |(quote, h)| quote.balance.cost(h, true))
    }

    /// It would have to pay for this run: its included minutes left (less what runs in
    /// flight may bill) don't cover what the run may use.
    pub fn paid_for(&self, timeout_secs: Option<u64>) -> bool {
        self.policy.borrowed.is_none() && over(self.minutes_left, self.need(timeout_secs))
    }

    /// Not even with nothing else running would this month's included minutes cover it.
    pub fn spent_for(&self, timeout_secs: Option<u64>) -> bool {
        over(self.minutes_left_idle, self.idle_need(timeout_secs))
    }

    /// It may take this run, given whether the run may pay: within its allowance, or
    /// past it when the run may pay and the allowance isn't a hard cap.
    pub fn may_take(&self, timeout_secs: Option<u64>, may_pay: bool) -> bool {
        !self.paid_for(timeout_secs) || (may_pay && !self.hard_cap && !self.policy.included_only)
    }

    /// An amount in its allowance's unit, for messages: "£3.20" or "120 minutes".
    pub fn amount(&self, x: f64) -> String {
        match self.currency.as_deref() {
            Some("GBP") => format!("£{x:.2}"),
            Some("USD") => format!("${x:.2}"),
            Some("EUR") => format!("€{x:.2}"),
            Some(c) => format!("{x:.2} {c}"),
            None => format!("{x:.0} minutes"),
        }
    }

    fn is_warm_for(&self, workspace: &str) -> bool {
        self.persistent && self.warm.contains(workspace)
    }

    pub fn exact(&self, workspace: &str, demand: &Demand) -> bool {
        let Some(key) = demand.cache_keys.get(&self.name) else { return false };
        self.persistent
            && self.policy.free.iter().any(|slot| {
                self.policy.last.get(slot).is_some_and(|(ws, k, _)| ws == workspace && k.as_ref() == Some(key))
            })
    }

    pub fn maximum_usd(&self, timeout: Option<u64>) -> Option<u64> {
        if self.own {
            return Some(0);
        }
        if self.hard_cap {
            return None;
        }
        let units = self.need(timeout);
        let included = self.minutes_left?.max(0.0);
        if units <= included {
            return Some(0);
        }
        let price = self.policy.price_usd_micros?;
        Some(crate::state::budget::Charge::quote(included, price, units).reserved)
    }

    /// Spending a projected slot prevents another waiter from counting the
    /// same cache hit in this allocation pass.
    fn best_slot(&self, w: &Waiter) -> Option<u32> {
        if let Some(slot) = self.policy.borrowed {
            return Some(slot);
        }
        if let Some(worker) = &self.policy.worker {
            return match worker.get(&w.id) {
                Some(crate::worker_queue::Status::Ready { slot }) if self.policy.free.contains(slot) => Some(*slot),
                _ => None,
            };
        }
        let key = w.demand.cache_keys.get(&self.name);
        self.policy.free.iter().copied().min_by_key(|n| match self.policy.last.get(n) {
            Some((ws, k, _)) if ws == &w.workspace && key.is_some() && k.as_ref() == key => (0, 0, *n),
            Some((ws, _, _)) if ws == &w.workspace => (1, 0, *n),
            None => (2, 0, *n),
            Some((_, _, when)) => (3, *when, *n),
        })
    }
}

/// `need` included minutes don't fit in what's `left`.
pub(crate) fn over(left: Option<f64>, need: f64) -> bool {
    matches!(left, Some(m) if m <= 0.0 || m < need)
}

#[derive(Debug, Clone)]
pub struct Waiter {
    /// Only intercepted commands prefer the first target unconditionally.
    pub move_after_us: Option<u64>,
    pub order_us: u64,
    pub demand: Demand,
    pub id: String,
    /// Target names it may run on.
    pub eligible: Vec<String>,
    /// When it may start paying (microseconds since the epoch), or None for never.
    pub pay_after_us: Option<u64>,
    pub workspace: String,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Decision {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warm_parent: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub toolchains: Vec<crate::software::managed::Offer>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub wakes: BTreeMap<String, crate::wake::Report>,
    #[serde(skip)]
    pub probe: bool,
    #[serde(skip)]
    pub queue: BTreeMap<String, Option<u64>>,
    pub target: Option<String>,
    pub slot: Option<u32>,
    pub claim: Option<Claim>,
    pub reasons: BTreeMap<String, String>,
    // Earlier provisional allocations in this pass have no durable
    // reservations yet. Preserve the actual inputs to this comparison.
    #[serde(skip)]
    pub projected: BTreeMap<String, (f64, Option<u64>)>,
    pub impossible: BTreeSet<String>,
    pub decided_by: Option<&'static str>,
}

/// A command ready here never leaves. For a busy machine use the
/// remaining expected wait, not the entire wait again on every tick.
fn stay_here(w: &Waiter, here: &TargetView, other: &TargetView, now: u64) -> Option<String> {
    let limit = w.move_after_us?;
    let waited = now.saturating_sub(w.order_us);
    let key = &w.demand.key;
    if let (Some(local), Some(remote)) = (here.policy.timing.get(key), other.policy.timing.get(key)) {
        if here.policy.held {
            return None;
        }
        let here_ms = local.median_run_ms.saturating_add(local.median_wait_ms.saturating_sub(waited / 1000));
        return (here_ms <= remote.median_run_ms)
            .then(|| format!("estimated finish here {here_ms}ms vs {}ms away", remote.median_run_ms));
    }
    (waited < limit).then(|| format!("waiting {}s before moving", limit / 1_000_000))
}

/// Every caller computes the same allocation under the queue lock. The first
/// pass considers people and agents whose wait has expired on each target.
/// The second uses any remaining capacity for agents in ticket order.
pub fn allocate(targets: &[TargetView], waiters: &[Waiter], now_us: u64) -> BTreeMap<String, Decision> {
    let mut views = targets.to_vec();
    let mut decisions = BTreeMap::<String, Decision>::new();
    for priority in [true, false] {
        for w in waiters {
            let decision = decisions.entry(w.id.clone()).or_default();
            if decision.target.is_some() {
                continue;
            }
            for t in &mut views {
                t.policy.borrowed = t.policy.rentals.iter().find_map(|(n, ready)| {
                    ready
                        .fits(&w.workspace, w.demand.principal.as_ref(), w.timeout_secs, now_us / 1_000_000)
                        .then_some(*n)
                });
            }
            let may_pay = w.pay_after_us.is_some_and(|t| now_us >= t);
            let here = w.move_after_us.and_then(|_| views.iter().find(|v| Some(&v.name) == w.eligible.first()));
            let mut ready = Vec::new();
            let mut unasked = Vec::new();
            for (i, t) in views.iter().enumerate().filter(|(_, t)| w.eligible.contains(&t.name)) {
                let promoted = w.demand.agent.is_none()
                    || now_us.saturating_sub(w.order_us) >= here.unwrap_or(t).policy.agent_wait_us;
                if promoted != priority {
                    continue;
                }
                if t.minutes_left != targets[i].minutes_left
                    && let Some(left) = t.minutes_left
                {
                    decision.projected.insert(t.name.clone(), (left, t.maximum_usd(w.timeout_secs)));
                }
                if let Some(local) = here
                    && local.name != t.name
                {
                    if let Some(reason) = stay_here(w, local, t, now_us) {
                        decision.reasons.insert(t.name.clone(), reason);
                        continue;
                    }
                    if !t.policy.held {
                        decision.probe = true;
                        if t.policy.machine.is_none() {
                            if t.policy.unsupported {
                                decision.impossible.insert(t.name.clone());
                            }
                            decision.reasons.insert(
                                t.name.clone(),
                                t.policy.probe_error.clone().unwrap_or_else(|| "waiting for xtd probe".into()),
                            );
                            continue;
                        }
                    }
                }
                let mut tools = Vec::new();
                if let Some(required) = w.demand.software.get(&t.name) {
                    if !t.policy.toolchains && required.requires_catalogue() {
                        decision.impossible.insert(t.name.clone());
                        decision.reasons.insert(t.name.clone(), "needs an owner-managed tool catalogue".into());
                        continue;
                    }
                    let inventory = if t.policy.local {
                        w.demand.local_software.as_ref()
                    } else {
                        t.policy.machine.as_ref().and_then(|m| m.reading.software.as_ref())
                    };
                    if let Some(inv) = inventory.filter(|inv| inv.covers(required)) {
                        match crate::software::managed::select(
                            required,
                            inv,
                            t.policy.toolchains && w.move_after_us.is_none(),
                        ) {
                            Ok(selected) => tools = selected,
                            Err(reason) => {
                                decision.impossible.insert(t.name.clone());
                                decision.reasons.insert(t.name.clone(), reason);
                                continue;
                            }
                        }
                    } else if !t.policy.held {
                        if t.policy.unsupported || t.policy.local {
                            decision.impossible.insert(t.name.clone());
                        } else {
                            decision.probe = true;
                        }
                        let reason =
                            t.policy.probe_error.clone().unwrap_or_else(|| "waiting for software inventory".into());
                        decision.reasons.insert(t.name.clone(), reason);
                        continue;
                    }
                }
                let fit = t.policy.machine.as_ref().map(|m| m.fit(&w.demand));
                let reason = match fit {
                    Some(Fit::Impossible(s)) => {
                        decision.impossible.insert(t.name.clone());
                        s
                    }
                    _ if t.policy.held => "held".into(),
                    _ if t.policy.probe_error.is_some()
                        && (t.policy.probe_required
                            || w.demand.needs != Default::default()
                            || (!t.policy.unsupported && w.demand.class != crate::classify::Class::Pass)) =>
                    {
                        if t.policy.unsupported {
                            decision.impossible.insert(t.name.clone());
                        }
                        t.policy.probe_error.clone().unwrap()
                    }
                    Some(Fit::Busy(s)) => s,
                    _ if t.policy.recovering.contains(&w.id) => "waiting for a second quiet reading".into(),
                    _ if t.policy.worker.is_some() && t.best_slot(w).is_none() => {
                        use crate::worker_queue::Status;
                        match t.policy.worker.as_ref().and_then(|m| m.get(&w.id)) {
                            Some(Status::Refused { reason }) => {
                                decision.impossible.insert(t.name.clone());
                                reason.clone()
                            }
                            status => {
                                // Ask a preferred worker once before falling through to
                                // a more expensive target. A real queue wait leaves
                                // other ready targets available immediately.
                                if status.is_none() && t.room > 0 {
                                    unasked.push(i);
                                }
                                decision.probe = true;
                                decision.queue.insert(
                                    t.name.clone(),
                                    t.policy.machine.as_ref().and_then(|m| m.peaks.get(&w.demand.key).copied()),
                                );
                                match status {
                                    Some(Status::Waiting { reason }) => format!("worker queue: {reason}"),
                                    Some(Status::Ready { .. }) => "waiting for worker slot confirmation".into(),
                                    _ => "waiting for worker queue".into(),
                                }
                            }
                        }
                    }
                    _ if t.room == 0 && t.policy.borrowed.is_none() => "no free slot".into(),
                    _ if !t.may_take(w.timeout_secs, may_pay) => "insufficient included minutes or budget".into(),
                    _ => {
                        let claim = match fit {
                            Some(Fit::Ready(c)) => Some(c),
                            _ => None,
                        };
                        ready.push((i, claim, tools));
                        continue;
                    }
                };
                decision.reasons.insert(t.name.clone(), reason);
            }
            ready.sort_by(|a, b| {
                let first = |i: usize| here.is_some_and(|local| local.name == views[i].name);
                first(b.0).cmp(&first(a.0)).then_with(|| preference(&views[a.0], &views[b.0], w))
            });
            let Some((i, claim, tools)) = ready.first() else { continue };
            let winner = &views[*i];
            if !here.is_some_and(|local| local.name == winner.name)
                && unasked.iter().any(|j| preference(&views[*j], winner, w).is_lt())
            {
                continue;
            }
            decision.target = Some(winner.name.clone());
            decision.probe = false;
            decision.slot = winner.best_slot(w);
            decision.warm_parent =
                winner.policy.borrowed.and_then(|n| winner.policy.rentals.get(&n)).map(|p| p.parent.clone());
            decision.claim = claim.clone();
            decision.toolchains = tools.clone();
            decision.decided_by =
                Some(ready.get(1).map_or("only fit", |(j, _, _)| deciding_key(winner, &views[*j], w)));
            if let Some(local) = here
                && local.name != winner.name
            {
                decision.decided_by = Some(
                    if local.policy.timing.contains_key(&w.demand.key)
                        && winner.policy.timing.contains_key(&w.demand.key)
                    {
                        "earlier estimated finish"
                    } else {
                        "move_after elapsed"
                    },
                );
            }
            for (j, _, _) in ready.iter().skip(1) {
                decision
                    .reasons
                    .insert(views[*j].name.clone(), format!("lost on {}", deciding_key(winner, &views[*j], w)));
            }
            let need = winner.need(w.timeout_secs);
            let units = winner.oracle_units(w.timeout_secs).map(|(_, h)| h);
            let pool = winner.pool.clone();
            let local = winner.policy.local;
            for (j, v) in views.iter_mut().enumerate() {
                if *i == j {
                    if let Some(slot) = v.policy.borrowed {
                        v.policy.rentals.remove(&slot);
                    } else {
                        v.room -= 1;
                        if let Some(slot) = decision.slot {
                            v.policy.free.remove(&slot);
                        }
                    }
                }
                if v.pool == pool {
                    if let (Some(h), Some(q)) = (units, &mut v.policy.oracle) {
                        q.balance.reserve(h);
                    }
                    v.minutes_left = v.minutes_left.map(|m| m - need);
                }
                if (*i == j || (local && v.policy.local))
                    && let (Some(m), Some(c)) = (&mut v.policy.machine, claim)
                {
                    m.used.consume(w.demand.class, c);
                }
            }
        }
    }
    decisions
}

// Keep sorting and explanations on one comparison path. A missing
// quote is not a zero price. Compare only paid overages in USD, never
// a monetary cap with another provider's pool of included minutes.
fn compare(a: &TargetView, b: &TargetView, w: &Waiter) -> (Ordering, &'static str) {
    let paid = |t: &TargetView| t.paid_for(w.timeout_secs);
    let amount = |t: &TargetView| if paid(t) { t.maximum_usd(w.timeout_secs) } else { None };
    let needs_package = |t: &TargetView| {
        let inventory = if t.policy.local {
            w.demand.local_software.as_ref()
        } else {
            t.policy.machine.as_ref().and_then(|m| m.reading.software.as_ref())
        };
        t.policy.toolchains
            && w.demand
                .software
                .get(&t.name)
                .zip(inventory)
                .is_some_and(|(req, inv)| inv.covers(req) && crate::software::mismatch(req, inv).is_some())
    };
    let needs_image = |t: &TargetView| t.policy.machine.as_ref().is_some_and(|m| m.reading.image_cached == Some(false));
    let startup = |t: &TargetView| t.policy.startup.as_ref().map(|e| e.seconds);
    let known_first = |x: Option<u64>, y: Option<u64>| (x.is_none(), x).cmp(&(y.is_none(), y));
    let included = |t: &TargetView| if paid(t) || t.hard_cap { 0.0 } else { t.minutes_left.unwrap_or(0.0) };
    [
        (paid(a).cmp(&paid(b)), "paid capacity"),
        (b.exact(&w.workspace, &w.demand).cmp(&a.exact(&w.workspace, &w.demand)), "cache key"),
        (b.is_warm_for(&w.workspace).cmp(&a.is_warm_for(&w.workspace)), "workspace affinity"),
        (b.own.cmp(&a.own), "ownership"),
        (a.hard_cap.cmp(&b.hard_cap), "included capacity"),
        (known_first(amount(a), amount(b)), "maximum charge"),
        (b.policy.borrowed.is_some().cmp(&a.policy.borrowed.is_some()), "warm rental"),
        (included(b).total_cmp(&included(a)), "included minutes"),
        (needs_image(a).cmp(&needs_image(b)), "cached image"),
        (needs_package(a).cmp(&needs_package(b)), "installed tools"),
        (known_first(startup(a), startup(b)), "start time"),
        (b.room.cmp(&a.room), "free slots"),
        (b.priority.cmp(&a.priority), "priority"),
        (a.name.cmp(&b.name), "name"),
    ]
    .into_iter()
    .find(|(order, _)| !order.is_eq())
    .unwrap_or((Ordering::Equal, "name"))
}

fn deciding_key(a: &TargetView, b: &TargetView, w: &Waiter) -> &'static str {
    if w.move_after_us.is_some() && w.eligible.first() == Some(&a.name) { "room here" } else { compare(a, b, w).1 }
}
pub(crate) fn preference(a: &TargetView, b: &TargetView, w: &Waiter) -> Ordering {
    compare(a, b, w).0
}

/// Why a waiter that may never pay can't run this month on any target it may use:
/// each one's included minutes are spent, by the ledger alone, past what it may
/// bill. None when some target could take it, now or once runs in flight end.
pub fn never_this_month(targets: &[TargetView], w: &Waiter) -> Option<String> {
    let mut why = Vec::new();
    for name in &w.eligible {
        let t = targets.iter().find(|t| &t.name == name)?;
        if t.policy
            .rentals
            .values()
            .any(|r| r.fits(&w.workspace, w.demand.principal.as_ref(), w.timeout_secs, crate::time::now_s()))
        {
            return None;
        }
        // A run that may pay can still go anywhere but a spent budget.
        if !t.spent_for(w.timeout_secs) || (w.pay_after_us.is_some() && !t.hard_cap && !t.policy.included_only) {
            return None;
        }
        let steps = if t.hard_cap { "starting, lingering and stopping" } else { "the job's own steps" };
        let what = match w.timeout_secs {
            Some(s) => format!("its timeout {}, plus {steps}", crate::duration::format(s)),
            None if t.hard_cap => format!("no timeout, so the longest one run may take, plus {steps}"),
            None => "no timeout, so the job's longest".into(),
        };
        let (left, need) = (t.minutes_left_idle.unwrap_or(0.0).max(0.0), t.idle_need(w.timeout_secs));
        why.push(if t.hard_cap {
            format!(
                "{} has {} of its budget left this month and this run may cost {} ({what})",
                t.name,
                t.amount(left),
                t.amount(need)
            )
        } else {
            format!(
                "{} has {left:.0} of its included minutes left this month and this run may use {need:.0} ({what})",
                t.name
            )
        });
    }
    if why.is_empty() {
        return None;
    }
    // A budget refuses whatever --paid says; included minutes only a run that may not pay.
    let minutes = w.eligible.iter().any(|n| targets.iter().any(|t| &t.name == n && !t.hard_cap));
    let restricted = targets.iter().any(|t| w.eligible.contains(&t.name) && t.policy.included_only);
    let tail = if restricted {
        "provider policy permits included minutes only"
    } else if minutes && w.pay_after_us.is_none() {
        "it may not pay"
    } else {
        "a budget is never passed"
    };
    Some(format!("{}; {tail}", why.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(name: &str, room: u32, warm: &[&str]) -> TargetView {
        TargetView {
            policy: Policy::default(),
            name: name.into(),
            room,
            own: true,
            persistent: true,
            pool: "own".into(),
            minutes_left: None,
            minutes_left_idle: None,
            minute_rate: 1.0,
            minimum_minutes: 0,
            job_max_secs: None,
            steps_secs: crate::kind::JOB_STEPS_SECS,
            hard_cap: false,
            currency: None,
            priority: 0,
            warm: warm.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn provider(name: &str, room: u32, left: f64) -> TargetView {
        TargetView {
            policy: Policy::default(),
            name: name.into(),
            room,
            own: false,
            persistent: false,
            pool: "ci".into(),
            minutes_left: Some(left),
            minutes_left_idle: Some(left),
            minute_rate: 1.0,
            minimum_minutes: 0,
            job_max_secs: None,
            steps_secs: crate::kind::JOB_STEPS_SECS,
            hard_cap: false,
            currency: None,
            priority: 0,
            warm: BTreeSet::new(),
        }
    }

    fn waiter(id: &str, eligible: &[&str], pay_after: Option<u64>) -> Waiter {
        Waiter {
            move_after_us: None,
            order_us: 0,
            demand: Demand::default(),
            id: id.into(),
            eligible: eligible.iter().map(|s| s.to_string()).collect(),
            pay_after_us: pay_after,
            workspace: "app".into(),
            timeout_secs: None,
        }
    }

    fn given(targets: &[TargetView], waiters: &[Waiter], now: u64) -> Vec<(String, String)> {
        allocate(targets, waiters, now).into_iter().filter_map(|(k, v)| v.target.map(|name| (k, name))).collect()
    }

    #[test]
    fn worker_queue_prefers_ready_owned_workers_without_blocking_alternatives() {
        use crate::worker_queue::Status;
        let mut owned = own("box", 2, &[]);
        owned.policy.free = [1, 2].into();
        owned.policy.worker = Some(BTreeMap::new());
        let mut paid = provider("paid", 1, 0.0);
        paid.policy.free = [1].into();
        let w = waiter("one", &["paid", "box"], Some(0));
        let choose =
            |t: &TargetView| allocate(&[t.clone(), paid.clone()], std::slice::from_ref(&w), 1).remove("one").unwrap();
        let d = choose(&owned);
        assert!(d.target.is_none() && d.queue.contains_key("box"));
        owned.policy.worker.as_mut().unwrap().insert("one".into(), Status::Waiting { reason: "busy".into() });
        assert_eq!(choose(&owned).target.as_deref(), Some("paid"));
        owned.policy.worker.as_mut().unwrap().insert("one".into(), Status::Ready { slot: 2 });
        let d = choose(&owned);
        assert_eq!(d.target.as_deref(), Some("box"));
        assert_eq!(d.slot, Some(2));
        owned.policy.free.remove(&2);
        assert_eq!(choose(&owned).target.as_deref(), Some("paid"));
    }

    #[test]
    fn shim_only_requests_a_probe_when_needed() {
        let mut w = waiter("run", &["here", "box"], None);
        w.move_after_us = Some(30_000_000);
        w.order_us = 10;
        let mut targets = [own("here", 0, &[]), own("box", 1, &["app"])];
        let decision =
            |targets: &[TargetView], now| allocate(targets, std::slice::from_ref(&w), now).remove("run").unwrap();
        assert!(!decision(&targets, 30_000_009).probe);
        assert!(decision(&targets, 30_000_010).probe);
        targets[0].room = 1;
        let d = decision(&targets, 30_000_010);
        assert_eq!(d.target.as_deref(), Some("here"));
        assert!(!d.probe);
    }

    #[test]
    fn a_cache_hit_beats_a_warm_workspace_and_is_only_spent_once() {
        let mut a = own("a", 2, &["app"]);
        let mut b = own("b", 2, &["app"]);
        for t in [&mut a, &mut b] {
            t.policy.free.extend([1, 2]);
            t.policy.last.insert(1, ("app".into(), Some("old".into()), 0));
        }
        b.policy.last.insert(2, ("app".into(), Some("new".into()), 0));
        let mut first = waiter("1", &["a", "b"], None);
        for key in ["a", "b"] {
            first.demand.cache_keys.insert(key.into(), "new".into());
        }
        let mut second = first.clone();
        second.id = "2".into();
        let decisions = allocate(&[a, b], &[first, second], 0);
        assert_eq!(decisions["1"].target.as_deref(), Some("b"));
        assert_eq!(decisions["1"].slot, Some(2));
        assert_eq!(decisions["1"].decided_by, Some("cache key"));
        assert_eq!(decisions["2"].target.as_deref(), Some("a"));
        assert_eq!(decisions["2"].slot, Some(1));
        assert_eq!(decisions["2"].decided_by, Some("free slots"));
    }

    #[test]
    fn people_go_first_until_an_agents_wait_expires() {
        let mut t = own("here", 1, &[]);
        t.policy.agent_wait_us = 10;
        let mut agent = waiter("1", &["here"], None);
        agent.demand.agent = Some("agent".into());
        agent.order_us = 1;
        let mut human = waiter("2", &["here"], None);
        human.order_us = 3;
        let targets = [t];
        let queue = [agent, human];
        assert_eq!(given(&targets, &queue, 10), [("2".into(), "here".into())]);
        assert_eq!(given(&targets, &queue, 11), [("1".into(), "here".into())]);
    }

    #[test]
    fn a_probe_failure_only_blocks_work_that_depends_on_it() {
        let mut t = own("box", 2, &["app"]);
        t.policy.probe_error = Some("no helper".into());
        t.policy.unsupported = true;
        let mut big = waiter("1", &["box", "here"], None);
        big.demand.needs.mem = 100;
        let small = waiter("2", &["box"], None);
        let d = allocate(&[t, own("here", 1, &[])], &[big, small], 0);
        assert_eq!(d["1"].target.as_deref(), Some("here"));
        assert!(d["1"].impossible.contains("box"));
        assert_eq!(d["2"].target.as_deref(), Some("box"));
    }

    #[test]
    fn warm_beats_cold() {
        let t = [own("a", 1, &[]), own("b", 1, &["app"])];
        assert_eq!(given(&t, &[waiter("1", &["a", "b"], None)], 0), [("1".into(), "b".into())]);
    }

    #[test]
    fn own_beats_free_minutes_and_more_minutes_win() {
        let t = [provider("p1", 4, 100.0), provider("p2", 4, 500.0), own("box", 1, &[])];
        let w = [waiter("1", &["p1", "p2", "box"], None), waiter("2", &["p1", "p2", "box"], None)];
        assert_eq!(given(&t, &w, 0), [("1".into(), "box".into()), ("2".into(), "p2".into())]);
    }

    #[test]
    fn paid_only_after_the_wait() {
        let t = [provider("spent", 4, 0.0)];
        let w = [waiter("1", &["spent"], Some(600))];
        assert!(given(&t, &w, 599).is_empty());
        assert_eq!(given(&t, &w, 600), [("1".into(), "spent".into())]);
        assert!(given(&t, &[waiter("2", &["spent"], None)], u64::MAX).is_empty());
    }

    #[test]
    fn free_beats_paid_even_when_paid_is_warm() {
        let mut sticky = provider("sticky", 1, 0.0);
        sticky.persistent = true;
        sticky.warm.insert("app".into());
        let t = [sticky, provider("cold", 1, 50.0)];
        assert_eq!(given(&t, &[waiter("1", &["sticky", "cold"], Some(0))], 1), [("1".into(), "cold".into())]);
    }

    #[test]
    fn first_come_first_served_per_target() {
        let t = [own("box", 1, &[])];
        let w = [waiter("old", &["box"], None), waiter("new", &["box"], None)];
        assert_eq!(given(&t, &w, 0), [("old".into(), "box".into())]);
    }

    #[test]
    fn a_younger_request_takes_a_target_no_older_one_can_use() {
        let t = [own("laptop", 0, &[]), own("box", 1, &[])];
        let w = [waiter("old", &["laptop"], None), waiter("new", &["box"], None)];
        assert_eq!(given(&t, &w, 0), [("new".into(), "box".into())]);
    }

    #[test]
    fn no_room_means_wait() {
        let t = [own("box", 0, &["app"])];
        assert!(given(&t, &[waiter("1", &["box"], None)], 0).is_empty());
    }

    #[test]
    fn start_time_precedes_headroom_but_cannot_bypass_cost_or_affinity() {
        let mut slow = own("slow", 4, &[]);
        slow.priority = 99;
        let mut fast = own("fast", 1, &[]);
        for (t, seconds) in [(&mut slow, 60), (&mut fast, 5)] {
            t.policy.startup = Some(crate::placement::startup::Estimate {
                source: "configured",
                seconds,
                samples: 0,
                last_measured: None,
            });
        }
        let choose = |a: &TargetView, b: &TargetView| {
            let w = waiter("r", &["slow", "fast"], Some(0));
            allocate(&[a.clone(), b.clone()], &[w], 0).remove("r").unwrap()
        };
        let d = choose(&slow, &fast);
        assert_eq!(d.target.as_deref(), Some("fast"));
        assert_eq!(d.decided_by, Some("start time"));
        assert_eq!(d.reasons["slow"], "lost on start time");
        slow.warm.insert("app".into());
        assert_eq!(choose(&fast, &slow).decided_by, Some("workspace affinity"));
        slow.warm.clear();
        fast.own = false;
        fast.minutes_left = Some(0.0);
        assert_eq!(choose(&fast, &slow).target.as_deref(), Some("slow"));
    }

    #[test]
    fn overage_uses_remaining_shared_allowance_and_unknown_prices_sort_last() {
        let mut a = runner("a", "shared", 1.0, 15.0, 15.0);
        let mut b = runner("b", "another", 1.0, 0.0, 0.0);
        a.policy.price_usd_micros = Some(100);
        b.policy.price_usd_micros = Some(50);
        let mut w = timed("later", &["a", "b"], Some(600));
        w.pay_after_us = Some(0);
        assert_eq!(a.maximum_usd(w.timeout_secs), Some(500));
        assert_eq!(b.maximum_usd(w.timeout_secs), Some(1000));
        assert_eq!(compare(&a, &b, &w), (Ordering::Less, "maximum charge"));
        let mut first = w.clone();
        first.id = "first".into();
        first.eligible = vec!["a".into()];
        let decisions = allocate(&[a.clone(), b.clone()], &[first, w.clone()], 0);
        assert_eq!(decisions["later"].target.as_deref(), Some("b"));
        assert_eq!(decisions["later"].projected["a"], (-5.0, Some(2000)));
        a.policy.price_usd_micros = None;
        assert_eq!(a.maximum_usd(w.timeout_secs), None);
        assert_eq!(compare(&a, &b, &w), (Ordering::Greater, "maximum charge"));
    }

    #[test]
    fn priority_then_name_break_ties() {
        let mut b = own("b", 1, &[]);
        b.priority = 5;
        let t = [own("a", 1, &[]), b];
        assert_eq!(given(&t, &[waiter("1", &["a", "b"], None)], 0), [("1".into(), "b".into())]);
        let t = [own("b", 1, &[]), own("a", 1, &[])];
        assert_eq!(given(&t, &[waiter("1", &["a", "b"], None)], 0), [("1".into(), "a".into())]);
    }

    /// A provider's runner at `rate` included minutes a minute, whose jobs have a limit.
    fn runner(name: &str, pool: &str, rate: f64, left: f64, idle: f64) -> TargetView {
        TargetView {
            pool: pool.into(),
            minutes_left_idle: Some(idle),
            minute_rate: rate,
            job_max_secs: Some(crate::kind::GITHUB_JOB_SECS),
            ..provider(name, 4, left)
        }
    }

    fn timed(id: &str, eligible: &[&str], timeout: Option<u64>) -> Waiter {
        Waiter { timeout_secs: timeout, ..waiter(id, eligible, None) }
    }

    #[test]
    fn a_run_fits_only_if_its_longest_job_does() {
        // 10 minutes plus the job's 10 of steps, at 5 a minute: 100.
        let t = [runner("bs", "blacksmith", 5.0, 100.0, 100.0)];
        assert_eq!(given(&t, &[timed("1", &["bs"], Some(600))], 0), [("1".into(), "bs".into())]);
        assert!(given(&t, &[timed("2", &["bs"], Some(601))], 0).is_empty());
        // No timeout: the job's default limit, 6 hours.
        assert!(given(&t, &[timed("3", &["bs"], None)], 0).is_empty());
        let big = [runner("bs", "blacksmith", 5.0, 1800.0, 1800.0)];
        assert_eq!(given(&big, &[timed("3", &["bs"], None)], 0), [("3".into(), "bs".into())]);
    }

    #[test]
    fn runners_of_one_provider_share_its_minutes_within_a_pass() {
        let t = [runner("bs", "blacksmith", 5.0, 120.0, 120.0), runner("bs8", "blacksmith", 2.5, 120.0, 120.0)];
        let w = [timed("1", &["bs", "bs8"], Some(600)), timed("2", &["bs", "bs8"], Some(600))];
        // The first takes 100 of the 120; the second would need 50 on bs8.
        assert_eq!(given(&t, &w, 0), [("1".into(), "bs".into())]);
    }

    #[test]
    fn never_this_month_only_when_the_ledger_alone_rules_it_out() {
        // Runs in flight hold the minutes back: it waits for them, it isn't refused.
        let held = [runner("bs", "blacksmith", 5.0, 0.0, 500.0)];
        assert!(given(&held, &[timed("1", &["bs"], Some(600))], 0).is_empty());
        assert_eq!(never_this_month(&held, &timed("1", &["bs"], Some(600))), None);
        // Spent by the ledger: refused, saying why.
        let spent = [runner("bs", "blacksmith", 5.0, 50.0, 50.0), own("box", 0, &[])];
        let why = never_this_month(&spent, &timed("1", &["bs"], Some(600))).unwrap();
        assert!(why.contains("bs has 50 of its included minutes left this month and this run may use 100"), "{why}");
        // A target of your own could still take it, once it has room.
        assert_eq!(never_this_month(&spent, &timed("1", &["bs", "box"], Some(600))), None);
        // A run that may pay later isn't refused.
        let w = Waiter { pay_after_us: Some(5), ..timed("1", &["bs"], Some(600)) };
        assert_eq!(never_this_month(&spent, &w), None);
    }
}
