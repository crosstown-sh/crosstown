//! Stopping what a run left behind when its xt went away: the local process
//! group, the command on an ssh host, a provider's run.

use anyhow::{Context, Result, ensure};

use crate::{
    config::Config,
    connector::{Backend, Cx, Recovery},
    state::{
        RunMeta, RunState, State,
        ci::{Event, Reservation},
    },
};

/// Stop what an orphaned run left running, then record the result.
pub fn reap(cfg: &Config, state: &State, m: &RunMeta) -> Result<()> {
    if m.shard.as_ref().is_some_and(|s| s.index == 0) {
        ensure!(state.owner_gone(&m.id)?, "group {} still has a live owner", m.id);
        for child in state.runs()? {
            if child.is_live() && child.shard.as_ref().is_some_and(|s| s.index > 0 && s.group == m.id) {
                reap(cfg, state, &child)?;
            }
        }
    }
    if let Some(parent) = &m.warm_parent {
        let pool = state.read_meta(parent)?;
        ensure!(
            pool.warm_pool
                && pool.slot == m.slot
                && pool.target == m.target
                && !pool.is_live()
                && state.dispatch(parent)?.and_then(|d| d.seconds()).is_some(),
            "settle warm rental {parent} before retiring {}",
            m.id
        );
        return retire_child(state, m.clone());
    }
    if m.container() && m.state == RunState::Running {
        let name = m.target.as_deref().context("missing container target")?;
        return crate::kind::container::reap(&Cx { name, target: cfg.target(name)?, state }, m);
    }
    if m.ci.is_some() || m.target.as_deref().is_some_and(|name| cfg.target(name).is_ok_and(|t| t.kind.is_executor())) {
        return recover_ci(cfg, state, m, Recovery::Cancel);
    }
    state.transition(&mut m.clone(), RunState::Cancelled, |m| {
        ensure!(state.owner_gone(&m.id)?, "run {} still has a live owner", m.id);
        // A queued SSH offer has no launch authority. The remote
        // supervisor tears setup down on EOF or its own offer expiry.
        if m.state == RunState::Running
            && let (Some(name), Some(slot)) = (m.target.as_deref(), m.slot)
        {
            let t = cfg.target(name)?;
            let Backend::Machine(provider) = t.backend() else {
                anyhow::bail!("unexpected provider for run {}", m.id);
            };
            provider.reconcile(&Cx { name, target: t, state }, m, slot)?;
        }
        Ok(())
    })
}

fn retire_child(state: &State, mut child: RunMeta) -> Result<()> {
    state.transition(&mut child, RunState::Cancelled, |m| {
        ensure!(state.owner_gone(&m.id)?, "run {} still has a live owner", m.id);
        Ok(())
    })
}

// Only after the provider confirmed termination and the parent settled.
pub(crate) fn retire_orphans(state: &State, pool: &RunMeta) -> Result<()> {
    for m in state.runs()? {
        if m.warm_parent.as_deref() == Some(&pool.id)
            && m.target == pool.target
            && m.slot == pool.slot
            && m.is_live()
            && state.owner_gone(&m.id)?
        {
            retire_child(state, m)?;
        }
    }
    Ok(())
}

/// Serialize reconciliation and cancellation under the run lock. The provider
/// call never holds the queue lock. A missing receipt does not undo a known exit.
pub fn recover_ci(cfg: &Config, state: &State, m: &RunMeta, recovery: Recovery) -> Result<()> {
    ensure!(state.owner_gone(&m.id)?, "run {} still has a live owner", m.id);
    // A command may still be using its slot after the foreground owner died.
    let _borrow = if m.warm_pool {
        Some(crate::external::pool::inner(state, &m.id)?.context("warm rental still in use")?)
    } else {
        None
    };
    let record = state.dispatch(&m.id)?.context("missing provider dispatch record")?;
    let fallback = if recovery == Recovery::Cancel { RunState::Cancelled } else { RunState::Failed };
    let (outcome, exit) = record.outcome.unwrap_or((fallback, None));
    let name = m.target.as_deref().context("missing provider target")?;
    let t = cfg.target(name)?;
    ensure!(t.kind.metered(), "{name} isn't a metered provider");
    if t.job_provider.is_some() {
        ensure!(m.ci.is_some(), "missing executor reservation");
        if let Some(claim) = &record.executor {
            ensure!(claim.lease == m.id && Some(claim.bound()?) == m.limit_secs, "invalid job claim");
        }
    }
    if t.connector().metered_machine() {
        ensure!(m.ci.is_some(), "missing original machine reservation");
        if let Some(claim) = &record.machine {
            ensure!(claim.lease == m.id, "machine lease does not match run");
            ensure!(Some(claim.bound()?) == m.limit_secs, "machine lifetime differs from reservation");
        }
    }
    let reservation = m.ci.clone().unwrap_or_else(|| Reservation::new(name, t));
    reservation.verify(name, t)?;
    state.transition(&mut m.clone(), outcome, |next| {
        if t.job_provider.is_some() {
            crate::external::executor::discard(state, &m.id)?;
        }
        let seconds = match record.seconds() {
            Some(secs) => secs,
            None => {
                let secs = match t.backend() {
                    Backend::Executor(executor) => executor
                        .reconcile(&Cx { name, target: t, state }, m, &record, recovery)
                        .context("provider cleanup still pending")?,
                    Backend::Machine(provider) => {
                        // Never sweep a machine whose worker may still be running.
                        use crate::state::ssh::{Execution, Phase};
                        let release = recovery == Recovery::Cancel
                            || (recovery == Recovery::Sweep
                                && record.machine.as_ref().is_some_and(|c| c.id.is_some())
                                && (m.warm_pool
                                    || Execution::load(state, &m.id, t)?.is_some_and(|worker| {
                                        matches!(worker.phase, Phase::Prepared | Phase::Discharged)
                                    })));
                        provider
                            .settle(&Cx { name, target: t, state }, &record, release)
                            .context("machine cleanup still pending")?
                    }
                };
                state.record_ci(&m.id, Event::Confirm(secs))?;
                secs
            }
        };
        state.settle_ci(m, &reservation, seconds)?;
        if t.kind.is_executor() {
            crate::kind::scratch::recover(state, m, t, &record)?;
        }
        next.exit = exit;
        Ok(())
    })?;
    if m.warm_pool {
        retire_orphans(state, m)?;
    }
    if let Some(n) = m.slot
        && let Some(mut lock) = state.try_slot(name, n)?
        && lock.note()?.split_whitespace().nth(1) == Some(&m.id)
    {
        lock.clear_note()?;
    }
    Ok(())
}

/// A queued request can recover capacity after a crash. Never cancel or
/// redispatch work on behalf of a waiter, even when the previous owner died.
pub fn check_waiting(cfg: &Config, state: &State, targets: &[String], quiet: bool) -> Result<bool> {
    let mut recovered = false;
    for m in state.runs()? {
        if m.ci.is_none() || !m.is_live() || !m.target.as_ref().is_some_and(|name| targets.contains(name)) {
            continue;
        }
        if crate::signals::stopping() {
            break;
        }
        if !state.owner_gone(&m.id).unwrap_or(false) {
            continue;
        }
        match recover_ci(cfg, state, &m, Recovery::Observe) {
            Ok(()) => recovered = true,
            Err(e) if !quiet => eprintln!("xt: run {} still pending: {e:#}", m.id),
            Err(_) => {}
        }
    }
    Ok(recovered)
}
