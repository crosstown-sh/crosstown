//! An explicitly started foreground owner reserves and settles one provider
//! lease per machine. A command borrows an inner lock, never the slot lock.
//! Losing any unconfirmed command retires the entire machine.
mod owner;

use super::{Request, ready_worker};
use crate::{
    config::{Kind, Target},
    identity::agent::Principal,
    kind::ssh::Remote,
    state::{Lock, RunMeta, RunState, State, Ticket, write_atomic},
    time,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs};

pub(crate) use owner::serve;

const CLEANUP: u64 = 60;

// A missing window means all day. Explicit windows are half-open in UTC
// and may wrap around midnight.
fn window(hours: Option<&str>, now: u64) -> Result<Option<u64>> {
    let Some(hours) = hours else { return Ok(Some(u64::MAX)) };
    let window = time::Hours::parse(hours).context("invalid warm_hours")?;
    ensure!(window.length >= 120, "warm_hours must span at least two minutes");
    Ok(window.until(now))
}

pub(crate) fn validate(t: &Target) -> Result<()> {
    if t.warm == 0 {
        ensure!(t.warm_hours.is_none(), "warm_hours requires warm > 0");
        return Ok(());
    }
    ensure!(
        t.kind == Kind::External && t.warm <= t.capacity(),
        "warm requires an external machine and cannot exceed slots"
    );
    window(t.warm_hours.as_deref(), 0)?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Ready {
    pub parent: String,
    pub until: u64,
    endpoint: String,
    binding: Option<String>,
}

fn scope(workspace: &str, principal: Option<&Principal>) -> String {
    let data = serde_json::to_vec(&(workspace, principal)).expect("string fields");
    crate::identity::hex(ring::digest::digest(&ring::digest::SHA256, &data).as_ref())
}

impl Ready {
    pub(crate) fn fits(&self, workspace: &str, principal: Option<&Principal>, timeout: Option<u64>, now: u64) -> bool {
        self.until.saturating_sub(now) > CLEANUP + timeout.unwrap_or(0).min(u64::MAX - CLEANUP)
            && self.binding.as_ref().is_none_or(|a| *a == scope(workspace, principal))
    }

    pub(crate) fn bound(&self) -> bool {
        self.binding.is_some()
    }

    fn save(&self, state: &State) -> Result<()> {
        Ok(write_atomic(&state.run_dir(&self.parent).join("ready.json"), &serde_json::to_vec(self)?)?)
    }

    fn load(state: &State, id: &str) -> Result<Self> {
        let record: Self = serde_json::from_slice(&fs::read(state.run_dir(id).join("ready.json"))?)?;
        ensure!(record.parent == id, "wrong pool owner");
        Ok(record)
    }
}

pub(crate) fn inner(state: &State, id: &str) -> Result<Option<Lock>> {
    ensure!(crate::config::valid_name(id) && !matches!(id, "." | ".."), "invalid pool id");
    state.try_lock(&format!("runs/{id}/borrow.lock"))
}

fn verify(m: &RunMeta, name: &str, t: &Target) -> Result<()> {
    ensure!(
        m.state == RunState::Running
            && m.warm_pool
            && m.target.as_deref() == Some(name)
            && m.slot.is_some_and(|n| n > 0 && n <= t.warm),
        "wrong warm rental"
    );
    let r = m.ci.as_ref().context("missing pool reservation")?;
    r.verify(name, t)?;
    ensure!(
        r.rate == t.rate() && r.minimum_minutes == t.minimum_minutes && r.provider == t.provider_name(name),
        "rental pricing changed"
    );
    Ok(())
}

pub(crate) fn available(state: &State, runs: &[RunMeta], name: &str, t: &Target) -> Result<BTreeMap<u32, Ready>> {
    let mut result = BTreeMap::new();
    if t.warm == 0 || window(t.warm_hours.as_deref(), time::now_s())?.is_none() || state.hold_reason(name).is_some() {
        return Ok(result);
    }
    for m in runs.iter().filter(|m| m.warm_pool && m.target.as_deref() == Some(name) && m.is_live()) {
        if verify(m, name, t).is_err() || !state.owner_alive(&m.id) {
            continue;
        }
        if !state.run_dir(&m.id).join("retire").exists()
            && let Ok(ready) = Ready::load(state, &m.id)
            && ready.until > time::now_s() + CLEANUP
            && let Some(lock) = inner(state, &m.id)?
            && lock.note()?.is_empty()
        {
            result.insert(m.slot.context("missing rental slot")?, ready);
        }
    }
    Ok(result)
}

// Called inside queue.lock. Recheck the inner lock and advertise the
// principal binding before allowing the caller to leave admission.
pub(crate) fn take(state: &State, ticket: &Ticket, parent: &str) -> Result<Option<(Lock, u64)>> {
    let Some(lock) = inner(state, parent)? else { return Ok(None) };
    if state.run_dir(parent).join("retire").exists() || !lock.note()?.is_empty() || !state.owner_alive(parent) {
        return Ok(None);
    }
    let Ok(mut ready) = Ready::load(state, parent) else { return Ok(None) };
    let now = time::now_s();
    if !ready.fits(&ticket.workspace, ticket.demand.principal.as_ref(), ticket.timeout_secs, now) {
        return Ok(None);
    }
    ready.binding = Some(scope(&ticket.workspace, ticket.demand.principal.as_ref()));
    ready.save(state)?;
    Ok(Some((lock, ready.until)))
}

pub(super) fn borrow(req: &Request, parent: &str) -> Result<Remote> {
    let state = req.state;
    let rental = state.read_meta(parent)?;
    verify(&rental, req.target_name, req.target)?;
    let m = state.read_meta(req.id)?;
    let ready = Ready::load(state, parent)?;
    ensure!(
        m.slot == rental.slot
            && m.warm_parent.as_deref() == Some(parent)
            && m.state == RunState::Running
            && ready.binding == Some(scope(&m.workspace, m.demand.principal.as_ref()))
            && state.owner_alive(parent),
        "warm rental no longer available"
    );
    let claim = state.dispatch(parent)?.and_then(|d| d.machine).context("missing rental claim")?;
    ensure!(
        claim.lease == parent
            && claim.id.is_some()
            && claim.expires_at >= ready.until
            && Some(claim.bound()?) == rental.limit_secs
            && ready.until > time::now_s() + CLEANUP,
        "invalid or expired warm claim"
    );
    let (host, _, _) = ready_worker(req, &claim, None, Some(&ready.endpoint))?;
    ensure!(state.owner_alive(parent) && ready.until > time::now_s() + CLEANUP, "warm rental lost during acquisition");
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_to_one_workspace_and_issuer_with_time_for_cleanup() {
        let p = Principal { name: "builder".into(), key: "worker".into(), issuer: "laptop".into() };
        let r = Ready {
            parent: "rental".into(),
            until: 1000,
            endpoint: "host".into(),
            binding: Some(scope("app", Some(&p))),
        };
        assert!(r.fits("app", Some(&p), Some(10), 929));
        assert!(!r.fits("app", Some(&p), Some(10), 930));
        assert!(!r.fits("other", Some(&p), None, 0));
        assert!(!r.fits("app", None, None, 0));
        assert!(!r.fits("app", Some(&Principal { key: "different".into(), ..p.clone() }), None, 0));
        assert!(!r.fits("app", Some(&Principal { issuer: "different".into(), ..p }), None, 0));
    }

    #[test]
    fn windows_wrap_in_utc_and_exclude_the_endpoint() {
        let night = Some("22:00-02:00");
        assert_eq!(window(night, 21 * 3600).unwrap(), None);
        assert_eq!(window(night, 22 * 3600).unwrap(), Some(26 * 3600));
        assert_eq!(window(night, 25 * 3600).unwrap(), Some(26 * 3600));
        assert_eq!(window(night, 26 * 3600).unwrap(), None);
        assert_eq!(window(Some("09:00-19:00"), 9 * 3600).unwrap(), Some(19 * 3600));
        for value in ["9:00-14:00", "24:00-02:00", "09:60-16:00", "12:00-12:00", "12:00-12:01"] {
            assert!(window(Some(value), 0).is_err());
        }
    }
}
