//! Probe outside the queue lock. Read a shared report and reserve the
//! selected resources under the same lock as the slot allocation.
pub(crate) mod startup;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs};

use crate::{
    admission::{self, Machine, Used},
    capacity::{self, Reading},
    config::{Config, Target},
    connector::Cx,
    route::{Decision, TargetView},
    state::{RunMeta, RunState, State, Ticket, write_atomic},
    time,
};

#[derive(Deserialize, Serialize)]
struct Sample {
    destination: String,
    received: u64,
    #[serde(default)]
    received_us: u64,
    #[serde(default)]
    software_received: Option<u64>,
    reading: Option<Reading>,
    error: Option<String>,
    #[serde(default)]
    unsupported: bool,
    #[serde(default)]
    unreachable: bool,
}

// A change to the search path invalidates both admission and displayed
// versions, without changing the recovery identity of jobs in flight.
fn probe_destination(t: &Target) -> Result<String> {
    let mut key = crate::state::ssh::destination(t)?;
    if let Some(platform) = crate::kind::ssh::declared_host(t) {
        let bytes = serde_json::to_vec(&("ssh-platform", platform, &t.xtd_path))?;
        let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
        key.push_str(&crate::identity::hex(digest.as_ref()));
    }
    if let Some(path) = crate::kind::ssh::inventory_path(t) {
        let digest = ring::digest::digest(&ring::digest::SHA256, path.as_bytes());
        key.push_str(&crate::identity::hex(digest.as_ref()));
    }
    Ok(key)
}

fn sample(state: &State, name: &str, target: &Target) -> Option<Sample> {
    let raw = fs::read(state.root.join("capacity").join(format!("{name}.json"))).ok()?;
    let mut s: Sample = serde_json::from_slice(&raw).ok()?;
    if !s.software_received.is_some_and(|at| time::now_s().checked_sub(at).is_some_and(|age| age <= 30))
        && let Some(reading) = s.reading.as_mut()
    {
        reading.software = None;
    }
    (s.destination == probe_destination(target).ok()? && time::now_s().checked_sub(s.received)? <= 30).then_some(s)
}

// A local pull can finish well within the probe cache window. Update only
// the image observation. Never extend the freshness of a capacity sample.
pub(crate) fn local_image_ready(state: &State, name: &str, target: &Target) -> Result<()> {
    let Some(_lock) = state.try_lock(&format!("capacity/{name}.lock"))? else { return Ok(()) };
    let Some(mut report) = sample(state, name, target) else { return Ok(()) };
    if let Some(reading) = &mut report.reading
        && reading.image_cached == Some(false)
    {
        reading.image_cached = Some(true);
        write_atomic(&state.root.join("capacity").join(format!("{name}.json")), &serde_json::to_vec(&report)?)?;
    }
    Ok(())
}

pub fn invalidate(state: &State, name: &str) {
    let _ = fs::remove_file(state.root.join("capacity").join(format!("{name}.json")));
}

pub fn latest(state: &State, name: &str, t: &Target) -> Option<Reading> {
    sample(state, name, t)?.reading
}

/// Last observed software remains visible for diagnostics even after
/// admission requires a newer reading or a slot invalidates the sample.
#[derive(Serialize)]
pub struct Observed {
    pub received: u64,
    pub inventory: crate::software::Inventory,
}

pub fn observed(state: &State, name: &str, t: &Target) -> Option<Observed> {
    let path = state.root.join("capacity").join(format!("{name}.software"));
    let (destination, received, inventory) =
        serde_json::from_slice::<(String, u64, crate::software::Inventory)>(&fs::read(path).ok()?).ok()?;
    (destination == probe_destination(t).ok()?).then_some(Observed { received, inventory })
}

// This is a diagnostic, independent of scheduling. An expired or invalidated
// admission sample must not turn a failed worker check into a free slot.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FailureReason {
    HelperUnavailable,
    Unreachable,
    CheckFailed,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ProbeFailure {
    pub reason: FailureReason,
    pub received: u64,
}

pub(crate) fn failed_check(state: &State, name: &str, t: &Target, err: &anyhow::Error) -> Result<()> {
    if !t.owned_worker() {
        return Ok(());
    }
    let reason = if err.is::<crate::kind::ssh::NoHelper>() {
        FailureReason::HelperUnavailable
    } else if err.is::<crate::kind::ssh::Unreachable>() {
        FailureReason::Unreachable
    } else {
        FailureReason::CheckFailed
    };
    // Neither SSH stderr nor a configured path belongs in the dashboard.
    let failure = ProbeFailure { reason, received: time::now_s() };
    let data = serde_json::to_vec(&(probe_destination(t)?, failure))?;
    write_atomic(&state.root.join("capacity").join(format!("{name}.failure")), &data)?;
    Ok(())
}

pub(crate) fn last_failure(state: &State, name: &str, t: &Target) -> Option<ProbeFailure> {
    if !t.owned_worker() {
        return None;
    }
    let bytes = fs::read(state.root.join("capacity").join(format!("{name}.failure"))).ok()?;
    let (destination, failure) = serde_json::from_slice::<(String, ProbeFailure)>(&bytes).ok()?;
    (destination == probe_destination(t).ok()?).then_some(failure)
}

pub fn save(state: &State, name: &str, t: &Target, reading: Result<Reading>) -> Result<()> {
    if let Err(err) = &reading {
        // Diagnostic storage must never interfere with admission.
        let _ = failed_check(state, name, t, err);
    }
    let unreachable = reading.as_ref().is_err_and(|e| e.is::<crate::kind::ssh::Unreachable>());
    let refused = reading.as_ref().is_err_and(|e| e.is::<crate::worker_queue::Refused>());
    let unsupported = refused || reading.as_ref().is_err_and(|e| e.is::<crate::kind::ssh::NoHelper>());
    let (mut reading, error) = match reading {
        Ok(r) => (Some(r), None),
        Err(e) if refused => (None, Some(format!("{e:#}"))),
        Err(e) => (None, Some(e.to_string())),
    };
    // A lightweight capacity refresh must neither erase nor extend
    // a version observation made by a previous explicit probe.
    let mut software_received = None;
    if let Some(r) = &mut reading {
        if let Some(inv) = r.software.as_ref() {
            let received = time::now_s();
            software_received = Some(received);
            let observation = (&probe_destination(t)?, received, inv);
            write_atomic(
                &state.root.join("capacity").join(format!("{name}.software")),
                &serde_json::to_vec(&observation)?,
            )?;
        } else if let Some(last) = sample(state, name, t) {
            software_received = last.software_received;
            r.software = last.reading.and_then(|old| old.software);
        }
    }
    let sample = Sample {
        software_received,
        reading,
        error,
        unsupported,
        unreachable,
        received: time::now_s(),
        received_us: time::now_us(),
        destination: probe_destination(t)?,
    };
    write_atomic(&state.root.join("capacity").join(format!("{name}.json")), &serde_json::to_vec(&sample)?)?;
    if sample.reading.is_some() && t.owned_worker() {
        let _ = fs::remove_file(state.root.join("capacity").join(format!("{name}.failure")));
    }
    Ok(())
}

fn needs_probe(t: &Target, ticket: &Ticket) -> bool {
    (t.probes_worker() && (crate::lease::is_id(&ticket.key) || !ticket.demand.software.is_empty()))
        || admission::uses_probe(t, &ticket.demand)
}

pub fn refresh(cfg: &Config, state: &State, ticket: &Ticket) -> Result<()> {
    refresh_waiting(cfg, state, ticket, &crate::wake::Attempts::default())
}

pub fn refresh_waiting(cfg: &Config, state: &State, ticket: &Ticket, waking: &crate::wake::Attempts) -> Result<()> {
    crate::billing::refresh(cfg, state, &ticket.eligible, false)?;
    for name in &ticket.eligible {
        let t = cfg.target(name)?;
        if (!t.probes_worker() && t.image_manifest.is_none() && t.vm.is_none())
            || !needs_probe(t, ticket)
            || state.hold_reason(name).is_some()
        {
            continue;
        }
        let Some(_guard) = state.try_lock(&format!("capacity/{name}.lock"))? else { continue };
        let deadline = waking.deadline(name);
        if deadline.is_some_and(|end| std::time::Instant::now() >= end) {
            continue;
        }
        let last = sample(state, name, t);
        let previous = last.as_ref().and_then(|s| s.reading.as_ref()?.software.as_ref());
        let missing = ticket.demand.software.get(name).filter(|needs| {
            (t.toolchains || !needs.requires_catalogue()) && !previous.is_some_and(|i| i.covers(needs))
        });
        if last.as_ref().is_some_and(|s| {
            let age = time::now_s().saturating_sub(s.received);
            if deadline.is_some() && s.reading.is_none() {
                // Let a burst share the wake probe without losing the first
                // retry to the ordinary three-second cache.
                return time::now_us().saturating_sub(s.received_us) < 200_000;
            }
            age < 3 && (missing.is_none() || s.reading.is_none())
        }) {
            continue;
        }
        let scan = if let Some(needs) = missing {
            // Probe the union to avoid two clients replacing each other's
            // reading with disjoint subsets while competing for a slot.
            let mut names = crate::software::probe_names(needs);
            if let Some(inv) = previous {
                names.extend(inv.requested.iter().cloned());
            }
            names.sort();
            names.dedup();
            if t.toolchains && crate::software::Scan::managed(&names.join(",")).is_err() {
                names = crate::software::probe_names(needs);
            }
            crate::software::Scan::Tools(names)
        } else {
            crate::software::Scan::Capacity
        };
        let mut reading = t.connector().probe_until(&Cx { name, target: t, state }, scan, deadline);
        if t.shares_host_resources() && (t.image_manifest.is_some() || t.vm.is_some()) {
            reading = reading.context(crate::worker_queue::Refused("local image check failed"));
        }
        // A short deadline belongs only to this caller. Keep the previous
        // sample for other tickets if we ran out of time during the probe.
        if deadline.is_some_and(|end| std::time::Instant::now() >= end) && reading.is_err() {
            continue;
        }
        save(state, name, t, reading)?;
    }
    Ok(())
}

fn recovery(previous: Option<Option<u64>>, busy: bool, sample: u64) -> Option<Option<u64>> {
    match (busy, previous) {
        (true, _) => Some(None),
        (false, Some(None)) => Some(Some(sample)),
        (false, Some(Some(first))) if sample <= first => previous,
        _ => None,
    }
}

/// Times are projections from this command's five most recent completed
/// runs on the same target. A joined caller has no slot or execution of
/// its own. Legacy records without precise endpoints are ineligible.
#[derive(Clone, Debug, Serialize)]
pub struct Estimate {
    source: &'static str,
    samples: usize,
    last_measured: u64,
    pub median_wait_ms: u64,
    pub median_run_ms: u64,
}

fn median(mut times: Vec<u64>) -> u64 {
    times.sort_unstable();
    let mid = times.len() / 2;
    if times.len().is_multiple_of(2) { times[mid - 1].midpoint(times[mid]) } else { times[mid] }
}

fn estimates(runs: &[RunMeta], name: &str, keys: &[&str]) -> BTreeMap<String, Estimate> {
    let mut samples = BTreeMap::<&str, Vec<(u64, u64, u64)>>::new();
    for m in runs {
        if m.state != RunState::Done
            || m.slot.is_none()
            || m.target.as_deref() != Some(name)
            || m.demand.key.is_empty()
            || !keys.contains(&m.demand.key.as_str())
        {
            continue;
        }
        let (Some(created), Some(start), Some(end)) = (m.created_us, m.started_us, m.ended_us) else { continue };
        if start < created || end <= start {
            continue;
        }
        let recent = samples.entry(&m.demand.key).or_default();
        recent.push((end, start - created, end - start));
        recent.sort_unstable_by(|a, b| b.cmp(a));
        recent.truncate(5);
    }
    samples
        .into_iter()
        .map(|(key, recent)| {
            let estimate = Estimate {
                source: "local run history",
                samples: recent.len(),
                last_measured: recent[0].0 / 1_000_000,
                median_wait_ms: median(recent.iter().map(|v| v.1).collect()).div_ceil(1000),
                median_run_ms: median(recent.iter().map(|v| v.2).collect()).div_ceil(1000),
            };
            (key.to_owned(), estimate)
        })
        .collect()
}

pub(crate) fn apply(
    console: crate::availability::Console,
    cfg: &Config,
    state: &State,
    runs: &[RunMeta],
    tickets: &mut [Ticket],
    targets: &mut [TargetView],
    executing: Option<&str>,
) -> Result<()> {
    let mut local = None;
    for view in targets {
        let name = &view.name;
        let t = cfg.target(name)?;
        let all_keys: Vec<_> =
            tickets.iter().filter(|w| w.eligible.contains(name)).map(|w| w.demand.key.as_str()).collect();
        if all_keys.is_empty() {
            continue;
        }
        view.policy.timing = estimates(runs, name, &all_keys);
        let keys: Vec<_> = tickets
            .iter()
            .filter(|w| w.eligible.contains(name) && needs_probe(t, w))
            .map(|w| w.demand.key.as_str())
            .collect();
        if keys.is_empty() {
            continue;
        }
        let mut used = Used::default();
        if view.policy.local || t.probes_worker() {
            for l in crate::lease::active(state)? {
                if (l.target == *name || (view.policy.local && l.ssh.is_none()))
                    && Some(l.id.as_str()) != executing
                    && l.run.is_none()
                    && let Some(claim) = l.claim
                {
                    used.consume(crate::classify::Class::Pass, &claim);
                }
            }
        }
        for run in runs.iter().filter(|r| r.is_live()) {
            let Some(active) = &run.target else { continue };
            if active != name
                && !(view.policy.local && cfg.targets.get(active).is_some_and(|t| t.shares_host_resources()))
            {
                continue;
            }
            if let Some(claim) = &run.claim
                && state.owner_alive(&run.id)
            {
                used.consume(run.demand.class, claim);
            }
        }
        let (reading, received) = if view.policy.local {
            if local.is_none() {
                local = Some(capacity::read(&state.root, vec![])?);
            }
            let mut r = local.clone().context("missing local reading")?;
            if t.image_manifest.is_some() || t.vm.is_some() {
                view.policy.probe_required = true;
                if let Some(report) = sample(state, name, t) {
                    r.image_cached = report.reading.and_then(|s| s.image_cached);
                    view.policy.unsupported = report.unsupported;
                    view.policy.probe_error = report.error;
                } else {
                    view.policy.probe_error = Some("waiting for local image check".into());
                }
            }
            let received = r.sampled_at;
            (r, received)
        } else {
            if t.worker_queue && executing.is_none() {
                let mut reports = BTreeMap::new();
                for ticket in tickets.iter().filter(|w| w.eligible.contains(name)) {
                    if let Some(report) = crate::worker_queue::status(state, ticket, name, t)? {
                        reports.insert(ticket.id.clone(), report);
                    }
                }
                view.policy.worker = Some(reports);
            }
            view.policy.probe_required = admission::requires_probe(t);
            let Some(report) = sample(state, name, t) else {
                view.policy.probe_error = Some("no fresh capacity reading".into());
                continue;
            };
            let Some(reading) = report.reading else {
                view.policy.unreachable = report.unreachable && t.wake.is_some();
                view.policy.unsupported = report.unsupported;
                view.policy.probe_error = Some(report.error.unwrap_or_else(|| "no capacity reading".into()));
                continue;
            };
            view.policy.free.retain(|n| reading.slots.iter().any(|s| s.slot == *n && (!s.busy || executing.is_some())));
            view.room = view.policy.free.len() as u32;
            // The host can be used by another client. Its own report wins over
            // local history even when our previous checkout had a different key.
            for slot in &reading.slots {
                if let Some(ws) = &slot.workspace {
                    let when = view.policy.last.get(&slot.slot).map_or(0, |(_, _, when)| *when);
                    view.policy.last.insert(slot.slot, (ws.clone(), slot.cache_key.clone(), when));
                } else {
                    view.policy.last.remove(&slot.slot);
                }
            }
            view.warm = view.policy.last.values().map(|(ws, _, _)| ws.clone()).collect();
            (reading, report.received)
        };
        let image = t.image.as_deref().filter(|_| t.pinned_guest());
        let history = admission::peaks(state, runs, name, image, &keys);
        let machine = Machine::new(t, reading, history, used, console);
        for ticket in tickets.iter_mut().filter(|w| w.eligible.contains(name) && needs_probe(t, w)) {
            let previous = ticket.recovering.get(name).copied();
            let next = recovery(previous, machine.overloaded(&ticket.demand), received);
            if next.is_some() {
                view.policy.recovering.insert(ticket.id.clone());
            }
            if previous != next {
                match next {
                    Some(first) => {
                        ticket.recovering.insert(name.clone(), first);
                    }
                    None => {
                        ticket.recovering.remove(name);
                    }
                }
                if executing.is_none() {
                    state.write_ticket(ticket)?;
                }
            }
        }
        view.policy.machine = Some(machine);
    }
    Ok(())
}

fn evidence(ticket: &Ticket, targets: &[TargetView], decision: &Decision) -> serde_json::Value {
    let now = time::now_s();
    let mut candidates = BTreeMap::new();
    for t in targets.iter().filter(|t| ticket.eligible.contains(&t.name)) {
        let machine = t.policy.machine.as_ref();
        let borrowed = decision.warm_parent.is_some() && decision.target.as_ref() == Some(&t.name);
        let reading = machine.map(|m| &m.reading);
        let peak = machine.and_then(|m| m.peaks.get(&ticket.demand.key));
        let software = if t.policy.local {
            ticket.demand.local_software.as_ref()
        } else {
            reading.and_then(|r| r.software.as_ref())
        };
        candidates.insert(
            &t.name,
            serde_json::json!({
                "reason": decision.reasons.get(&t.name), "free_slots":t.room, "held":t.policy.held,
                "minutes_left": t.minutes_left, "included_only":t.policy.included_only, "allowance": t.policy.balance, "warm": t.warm.contains(&ticket.workspace),
                "tags":t.policy.tags,"observed_tags":software.map(|s|s.tags()),
                "reading": reading, "age_seconds": reading.map(|r| now.saturating_sub(r.sampled_at)),
                "reserve": machine.map(|m| m.reserve), "learned_peak_bytes": peak,
                "probe_error": t.policy.probe_error,
                "worker_queue":t.policy.worker.as_ref().and_then(|m|m.get(&ticket.id)),
                "cache_key":ticket.demand.cache_keys.get(&t.name),
                "exact_cache_available":t.exact(&ticket.workspace,&ticket.demand),
                "timing_estimate":t.policy.timing.get(&ticket.demand.key),
                "startup":t.policy.startup,"minimum_minutes":t.minimum_minutes,
                "maximum_units":if borrowed {0.0}else{t.need(ticket.timeout_secs)},"maximum_usd_micros":if borrowed {Some(0)} else {t.maximum_usd(ticket.timeout_secs)},
                "after_earlier_waiters":decision.projected.get(&t.name).map(|(left,cost)|serde_json::json!({
                    "minutes_left":left,"maximum_usd_micros":cost
                })),
                "estimated_memory": machine.is_some() && ticket.demand.needs.mem == 0,
            }),
        );
    }
    serde_json::json!({
        "at":now, "run":ticket.id, "candidates":candidates,
        "class": ticket.demand.class,"principal":ticket.demand.principal, "agent": ticket.demand.agent.is_some(), "needs":ticket.demand.needs,
        "selectors":ticket.demand.selectors,"software":ticket.demand.software, "local_software": ticket.demand.local_software,
        "refused": ticket.refused,
    })
}

// The planner's provisional slot and resource claim have been released.
// Preserve the comparison that prompted the quote without implying a booking.
pub fn proposal(ticket: &Ticket, targets: &[TargetView], decision: &Decision) -> serde_json::Value {
    let mut data = evidence(ticket, targets, decision);
    let minutes = targets
        .iter()
        .find(|t| Some(&t.name) == decision.target.as_ref() && t.currency.is_none())
        .and_then(|t| t.minutes_left)
        .map(|m| m.max(0.0));
    data["proposal"] = serde_json::json!({
        "target":decision.target, "decided_by":decision.decided_by, "included_minutes_left":minutes,
    });
    data
}

pub fn record(
    state: &State,
    ticket: &Ticket,
    targets: &[TargetView],
    decision: &Decision,
    slot: Option<u32>,
) -> Result<()> {
    let mut note = decision.target.as_ref().map_or_else(
        || decision.reasons.iter().map(|(name, why)| format!("{name} {why}")).collect::<Vec<_>>().join(", "),
        |target| format!("{target} ({})", decision.decided_by.unwrap_or("available")),
    );
    if decision.warm_parent.is_some() {
        note.push_str(", warm rental already reserved");
    }
    if let Some(name) = &decision.target
        && let Some(ms) = decision.wakes.get(name).and_then(|r| r.ready_ms)
    {
        note.push_str(&format!(", ready {}s after wake request", ms.div_ceil(1000)));
    }
    let mut data = evidence(ticket, targets, decision);
    data["decision"] = serde_json::to_value(decision)?;
    data["slot"] = slot.into();
    data["summary"] = note.into();
    write_atomic(&state.run_dir(&ticket.id).join("placement.json"), &serde_json::to_vec_pretty(&data)?)?;
    Ok(())
}

#[test]
fn recovery_takes_two_different_consecutive_quiet_readings() {
    let busy = recovery(None, true, 5);
    let first = recovery(busy, false, 6);
    assert_eq!(first, Some(Some(6)));
    assert_eq!(recovery(first, false, 6), first);
    assert_eq!(recovery(first, true, 7), busy);
    assert_eq!(recovery(first, false, 7), None);
    assert_eq!(recovery(None, false, 7), None);
}

#[test]
fn timing_uses_recent_complete_executions_with_the_same_key_and_target() {
    let mut runs = Vec::new();
    for (index, ms) in [300, 400, 7, 6, 8, 5, 900, 222, 333, 444, 555].into_iter().enumerate() {
        let start = (index as u64 + 1) * 1_000_000;
        let mut m = RunMeta {
            created_us: Some(start - 2001),
            started_us: Some(start),
            ended_us: Some(start + ms * 1000),
            target: Some("here".into()),
            slot: Some(1),
            state: RunState::Done,
            ..Default::default()
        };
        m.demand.key = "k".into();
        match index {
            7 => m.slot = None,
            8 => m.state = RunState::Cancelled,
            9 => m.target = Some("box".into()),
            10 => m.created_us = Some(start + 1),
            _ => (),
        }
        runs.push(m);
    }
    runs.reverse();
    let history = estimates(&runs, "here", &["k"]);
    assert_eq!(history["k"].samples, 5);
    assert_eq!(history["k"].median_wait_ms, 3);
    assert_eq!(history["k"].median_run_ms, 7);
    assert!(estimates(&runs, "here", &["different"]).is_empty());
    assert_eq!(median(vec![5000, 4000]), 4500);
}
