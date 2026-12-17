//! The commands besides `run`.

use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::{
    config::{self, Config},
    connector::{Backend, Cx, Recovery},
    duration,
    state::{RunMeta, RunState, State},
    time,
};

fn age(m: &RunMeta) -> String {
    let from = m.started.unwrap_or(m.created);
    duration::format(m.ended.unwrap_or_else(time::now_s).saturating_sub(from))
}

fn clip(s: &str, n: usize) -> String {
    let one_line = s.replace('\n', " ");
    if one_line.chars().count() <= n {
        one_line
    } else {
        format!("{}...", one_line.chars().take(n - 3).collect::<String>())
    }
}

/// A live run whose xt process went away.
fn orphaned(state: &State, m: &RunMeta) -> bool {
    m.is_live() && !state.owner_alive(&m.id)
}

pub fn ps(state: &State, all: bool) -> Result<i32> {
    let runs = state.runs()?;
    let principal = crate::identity::agent::current(state)?.map(|g| g.principal());
    let shown: Vec<&RunMeta> = runs
        .iter()
        .filter(|m| (all || m.is_live()) && principal.as_ref().is_none_or(|p| m.demand.principal.as_ref() == Some(p)))
        .collect();
    if shown.is_empty() {
        println!("no runs");
        return Ok(0);
    }
    println!("{:<18}  {:<10}  {:<14}  {:>7}  {:<12}  COMMAND", "RUN", "STATE", "TARGET", "TIME", "WORKSPACE");
    for m in shown {
        let st = match (m.state, m.exit) {
            (RunState::Done, Some(c)) => format!("exit {c}"),
            _ if orphaned(state, m) => "orphaned".into(),
            (RunState::Running, _) if crate::relief::status(state, &m.id).is_some_and(|v| v["paused"] == true) => {
                "paused".into()
            }
            _ => m.state.to_string(),
        };
        let target = match (&m.target, m.slot) {
            (Some(t), Some(s)) => format!("{t}/{s}"),
            _ => "-".into(),
        };
        let mut summary = if m.is_live() {
            std::fs::read(state.run_dir(&m.id).join("placement.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|value| value["summary"].as_str().map(|s| format!("  [{}]", clip(s, 120))))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if let Some(parent) = &m.retry_of {
            summary.push_str(&format!("  [retry of {parent}]"));
        }
        println!(
            "{:<18}  {:<10}  {:<14}  {:>7}  {:<12}  {}{summary}",
            m.id,
            st,
            target,
            age(m),
            clip(&m.workspace, 12),
            clip(&m.command, 60)
        );
    }
    Ok(0)
}

pub fn placement(state: &State, run: &str) -> Result<i32> {
    let m = state.find_run(run)?;
    crate::identity::agent::check_run(state, &m)?;
    let data = std::fs::read_to_string(state.run_dir(&m.id).join("placement.json"))
        .context("no placement recorded for this run")?;
    let mut report: serde_json::Value = serde_json::from_str(&data)?;
    if let Some(parent) = m.retry_of {
        report["retry_of"] = parent.into();
    }
    if let Some(pressure) = crate::relief::status(state, &m.id) {
        report["pressure"] = pressure;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(0)
}

pub fn cancel(cfg: &Config, state: &State, run: &str) -> Result<i32> {
    let meta = state.find_run(run)?;
    crate::identity::agent::check_run(state, &meta)?;
    if !meta.is_live() {
        println!("run {} already ended ({})", meta.id, meta.state);
        return Ok(0);
    }
    // Pool slots share a process. Retire only the selected rental.
    let requested = if meta.warm_pool && state.owner_alive(&meta.id) {
        std::fs::write(state.run_dir(&meta.id).join("retire"), [])?;
        true
    } else {
        state.signal_owner(&meta, libc::SIGTERM)
    };
    if requested {
        // Its xt stops the run and cleans up; a provider may take a minute to confirm.
        for _ in 0..1500 {
            std::thread::sleep(Duration::from_millis(100));
            let m = state.read_meta(&meta.id)?;
            if !m.is_live() {
                println!("run {} {}", m.id, m.state);
                return Ok(0);
            }
            if !state.owner_alive(&m.id) {
                return cancel_orphan(cfg, state, &m.id);
            }
        }
        bail!("run {} hasn't stopped after two and a half minutes (xt pid {})", meta.id, meta.pid);
    }
    cancel_orphan(cfg, state, &meta.id)
}

fn cancel_orphan(cfg: &Config, state: &State, id: &str) -> Result<i32> {
    // The owner could have recorded its exit just before dropping its lock.
    let meta = state.read_meta(id)?;
    if !meta.is_live() {
        println!("run {} already ended ({})", meta.id, meta.state);
        return Ok(0);
    }
    if meta.lease.is_some() {
        crate::lease::recover(cfg, state, &meta)?;
    } else {
        crate::reap::reap(cfg, state, &meta)?;
    }
    println!("run {} {} (its xt had gone)", meta.id, state.read_meta(id)?.state);
    Ok(0)
}

/// Observing a job must never stop it. Try every pending record even when
/// one provider is offline, reporting unresolved runs to scripts via exit 1.
pub fn reconcile(cfg: &Config, state: &State, run: Option<&str>) -> Result<i32> {
    if run.is_some_and(crate::lease::is_id) {
        return Ok(i32::from(crate::lease::reconcile_pending(cfg, state, run)?));
    }
    let runs = match run {
        Some(id) => vec![state.find_run(id)?],
        None => state.runs()?,
    };
    let mut pending = run.is_none() && crate::lease::reconcile_pending(cfg, state, None)?;
    for m in runs {
        if let Some(id) = &m.lease
            && m.is_live()
            && state.owner_gone(&m.id)?
        {
            match crate::lease::recover(cfg, state, &m) {
                Ok(()) => println!("lease {id} reconciled"),
                Err(e) => {
                    pending = true;
                    eprintln!("xt: lease {id} still pending: {e:#}");
                }
            }
            continue;
        }
        if m.ci.is_none() || !m.is_live() || !state.owner_gone(&m.id)? {
            if run.is_some() {
                println!("run {} has no orphaned provider charge", m.id);
            }
            continue;
        }
        match crate::reap::recover_ci(cfg, state, &m, Recovery::Observe) {
            Ok(()) => println!("run {} reconciled", m.id),
            Err(e) => {
                pending = true;
                eprintln!("xt: run {} still pending: {e:#}", m.id);
            }
        }
    }
    Ok(i32::from(pending))
}

pub fn sweep(cfg: &Config, state: &State, target: &str) -> Result<i32> {
    let t = cfg.target(target)?;
    let mut pending = false;
    for m in state.runs()? {
        if m.target.as_deref() != Some(target) || m.ci.is_none() || !m.is_live() || !state.owner_gone(&m.id)? {
            continue;
        }
        match crate::reap::recover_ci(cfg, state, &m, Recovery::Sweep) {
            Ok(()) => println!("run {} reconciled", m.id),
            Err(e) => {
                pending = true;
                eprintln!("xt: run {} still pending: {e:#}", m.id);
            }
        }
    }
    let cx = Cx { name: target, target: t, state };
    let status = match t.backend() {
        Backend::Executor(executor) => executor.sweep(&cx)?,
        Backend::Machine(provider) => provider.sweep(&cx)?,
    };
    Ok(status.max(i32::from(pending)))
}

pub fn hold(cfg: &Config, state: &State, target: &str, reason: Option<String>) -> Result<i32> {
    cfg.target(target)?;
    state.hold(target, reason.as_deref().unwrap_or(""))?;
    println!("{target} takes no new runs; running ones finish");
    Ok(0)
}

pub fn release(cfg: &Config, state: &State, target: &str) -> Result<i32> {
    cfg.target(target)?;
    if state.release(target)? {
        println!("{target} takes runs again");
    } else {
        println!("{target} wasn't held");
    }
    Ok(0)
}

pub(crate) fn inspect(cfg: &Config, state: &State, name: &str) -> Result<crate::capacity::Reading> {
    let t = cfg.target(name)?;
    let reading =
        t.connector().probe(&Cx { name, target: t, state }, crate::software::Scan::Full).inspect_err(|err| {
            // A failed refresh must not leave the last worker offer or
            // roster looking current. Keep dated software observations.
            if t.probes_worker() || t.image_manifest.is_some() || t.vm.is_some() {
                let _ = crate::placement::failed_check(state, name, t, err);
                crate::placement::invalidate(state, name);
            }
        })?;
    crate::placement::save(state, name, t, Ok(reading.clone()))?;
    Ok(reading)
}

pub fn probe(cfg: &Config, state: &State, name: &str) -> Result<i32> {
    // The web API and automatic refresh already hold this per-target lock.
    let _guard = cfg.target(name)?.owned_worker().then(|| state.lock(&format!("capacity/{name}.lock"))).transpose()?;
    let reading = inspect(cfg, state, name)?;
    println!("{}", serde_json::to_string_pretty(&reading)?);
    Ok(0)
}

fn target_reading(name: &str, t: &config::Target, state: &State) -> Option<crate::capacity::Reading> {
    if t.shares_host_resources() {
        // Rendering a read-only dashboard must never run an engine client.
        use crate::connector::Connector;
        let mut reading =
            crate::connector::Local.probe(&Cx { name, target: t, state }, crate::software::Scan::Capacity).ok()?;
        if let Some(latest) = crate::placement::latest(state, name, t) {
            reading.software = latest.software;
            reading.image_cached = latest.image_cached;
        }
        Some(reading)
    } else {
        crate::placement::latest(state, name, t)
    }
}

#[derive(PartialEq)]
enum WorkerSlot {
    Draining,
    Free,
    Busy,
    Offered,
    Unknown,
}

impl WorkerSlot {
    fn label(&self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Draining => "draining",
            Self::Busy => "busy on worker",
            Self::Offered => "offered by worker",
            Self::Unknown => "worker availability unknown",
        }
    }
}

fn worker_slot(reading: Option<&crate::capacity::Reading>, slot: u32, queued: bool) -> WorkerSlot {
    let Some(r) = reading else { return WorkerSlot::Unknown };
    let queue = r.worker_queue.as_ref();
    if queued && queue.is_none() {
        return WorkerSlot::Unknown;
    }
    if queue.is_some_and(|q| q.offered.binary_search(&slot).is_ok()) {
        return WorkerSlot::Offered;
    }
    match r.slots.get(slot as usize - 1).filter(|s| s.slot == slot) {
        Some(s) if !s.busy && queue.is_some_and(|q| q.draining) => WorkerSlot::Draining,
        Some(s) if !s.busy => WorkerSlot::Free,
        Some(_) => WorkerSlot::Busy,
        None => WorkerSlot::Unknown,
    }
}

fn vm_unchecked(t: &config::Target, reading: Option<&crate::capacity::Reading>) -> bool {
    (t.worker_vm() || t.vm.is_some()) && reading.and_then(|r| r.image_cached) != Some(true)
}

fn owner_wait<'a>(
    console: crate::availability::Console,
    t: &config::Target,
    reading: Option<&'a crate::capacity::Reading>,
) -> Option<&'a str> {
    if t.worker_queue {
        reading?.worker_queue.as_ref()?.owner_wait.as_deref()
    } else {
        console.waiting(t.hours, t.idle_for, t.on_battery)
    }
}

pub(crate) fn visible_runs(state: &State) -> Result<Vec<RunMeta>> {
    let grant = crate::identity::agent::current(state)?;
    let mut history = state.runs()?;
    if let Some(g) = &grant {
        let who = g.principal();
        history.retain(|m| m.demand.principal.as_ref() == Some(&who));
    }
    Ok(history)
}

pub fn target_report(cfg: &Config, state: &State, history: &[RunMeta]) -> Result<Vec<serde_json::Value>> {
    let mut report = Vec::new();
    let grant = crate::identity::agent::current(state)?;
    let now = time::now_s();
    let month = time::month(now);
    let traffic = grant.is_none().then(|| crate::state::traffic::Month::load(state, &month));
    let console = crate::availability::Console::local(cfg);
    for (name, t) in &cfg.targets {
        if grant.as_ref().is_some_and(|g| {
            !g.allows(name)
                || (!t.is_own() && !t.kind.metered())
                || t.kind == crate::config::Kind::Oracle
                || crate::secrets::policy(t, &[], Some(g), false).is_err()
                || t.env.keys().any(|k| !g.secret_allowed(k))
        }) {
            continue;
        }
        let caps = t.connector().capabilities(t);
        let reading = target_reading(name, t, state);
        let owner_wait = owner_wait(console, t, reading.as_ref());
        let failure = crate::placement::last_failure(state, name, t);
        let mut free = if failure.is_some() || owner_wait.is_some() || vm_unchecked(t, reading.as_ref()) {
            vec![]
        } else {
            state.free_slots(name, t.capacity())?
        };
        if t.owned_worker() {
            free.retain(|n| worker_slot(reading.as_ref(), *n, t.worker_queue) == WorkerSlot::Free);
        }
        let wake = if let Some(w) = &t.wake {
            Some(serde_json::json!({"relay":w.relay(),"wait_seconds":w.seconds()?}))
        } else {
            None
        };
        let software = crate::placement::observed(state, name, t);
        let hold = state.hold_reason(name).map(|r| if grant.is_some() { "held".to_string() } else { r });
        let pool = if t.warm > 0 {
            let ready = crate::external::pool::available(state, history, name, t)?;
            let active =
                history.iter().filter(|m| m.warm_pool && m.is_live() && m.target.as_ref() == Some(name)).count();
            Some(serde_json::json!({"configured":t.warm, "hours_utc":t.warm_hours, "active":active,
                "ready":ready.iter().map(|(slot,r)| serde_json::json!({"slot":slot,"until":r.until,"bound":r.bound()})).collect::<Vec<_>>()}))
        } else {
            None
        };
        let mut row = serde_json::json!({
            "login":t.login.as_ref().filter(|_|grant.is_none()).map(|l|l.summary()),
            "warm_pool":pool,
            "name":name, "kind":t.kind.name(), "catalog":crate::onboard::connections::catalog_key(t), "capabilities":caps, "os":t.os(), "arch":t.arch(),
            "auto":t.auto, "included_only":t.included_only(), "provider":t.provider_key(), "hold":hold,
            "container_image": t.image.as_ref().filter(|_| t.pinned_container()),
            "image_manifest": t.image_manifest,
            "provider_secrets":grant.is_none().then(|| crate::secrets::provider_review(t)).flatten(),
            "minimum_runtime":t.runtime, "egress":t.egress.as_ref().filter(|_|grant.is_none()),
            "project_repository":t.repo.as_deref().filter(|_| grant.is_none() && t.github_app.is_some()),
            "provider_tags":t.provider_tags, "target_tags":t.target_tags(), "tags":t.all_tags(),
            "slots":t.capacity(), "free_slots":free, "owner_wait":owner_wait, "wake":wake,
            "startup":crate::placement::startup::estimate(name,t,history,now),"minimum_minutes":t.minimum_minutes,
            "reserve":t.reserve, "reading":reading, "software":software,"observed_tags":software.as_ref().map(|s|s.inventory.tags()).unwrap_or_default(),
        });
        if let Some(failure) = failure {
            row["probe_failure"] = serde_json::to_value(failure)?;
        }
        if let Some(vm) = crate::kind::vm::describe(t) {
            row["vm_image"] = vm;
        } else if t.worker_vm() {
            row["worker_vm_image"] = serde_json::json!(t.image);
            if let Some(vm) = reading.as_ref().and_then(|r| r.vm_image.as_ref()) {
                row["vm_image"] = serde_json::json!(vm);
            }
        }
        if let Some(stats) = traffic.as_ref().and_then(|rows| rows.target(name, t)) {
            row["traffic"] = serde_json::json!({"month": month, "direct":stats.direct, "relay":stats.relay});
        }
        report.push(row);
    }
    Ok(report)
}

pub fn targets(cfg: &Config, state: &State, json: bool) -> Result<i32> {
    if json {
        let report = target_report(cfg, state, &visible_runs(state)?)?;
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({"version":1, "targets":report}))?);
        return Ok(0);
    }
    let history = state.runs()?;
    let now = time::now_s();
    let month = time::month(now);
    let traffic = crate::state::traffic::Month::load(state, &month);
    let console = crate::availability::Console::local(cfg);
    for (name, t) in &cfg.targets {
        let caps = t.connector().capabilities(t);
        let reading = target_reading(name, t, state);
        let owner_wait = owner_wait(console, t, reading.as_ref());
        let failure = crate::placement::last_failure(state, name, t);
        let mut line = format!("{name}  {}", t.kind.name());
        if !t.auto {
            line.push_str("  (not auto)");
        }
        if let Some(r) = state.hold_reason(name) {
            line.push_str(&if r.is_empty() { "  HELD".to_string() } else { format!("  HELD: {r}") });
        }
        println!("{line}");
        if let Some(failure) = &failure {
            use crate::placement::FailureReason;
            let reason = match failure.reason {
                FailureReason::HelperUnavailable => "xtd unavailable, check with xt doctor --ssh",
                FailureReason::Unreachable => "worker unreachable",
                FailureReason::CheckFailed => "worker check failed",
            };
            println!("  {reason} ({} ago)", duration::format(now.saturating_sub(failure.received)));
            println!("  retry with xt targets --probe {name}");
        }
        if let Some(stats) = traffic.target(name, t) {
            stats.print(name, &month);
        }
        if let Some(login) = &t.login {
            let opt = if login.profile.oauth.is_none() { " --token-stdin" } else { "" };
            println!("  provider access  xt login {}{opt}", login.provider);
        }
        if t.warm > 0 {
            let ready = crate::external::pool::available(state, &history, name, t)?;
            println!(
                "  warm pool  {} of {} ready, {} UTC",
                ready.len(),
                t.warm,
                t.warm_hours.as_deref().unwrap_or("all day")
            );
        }
        if t.github_app.is_some()
            && let Some(project) = &t.repo
        {
            println!("  project {project} (GitHub App)");
        }
        if let Some(wake) = &t.wake {
            let sender = if wake.relay() { "worker relay" } else { "this computer" };
            println!("  wake on LAN via {sender}, wait up to {}", duration::format(wake.seconds()?));
        }
        if failure.is_none()
            && let Some(s) = crate::placement::startup::estimate(name, t, &history, now)
        {
            let count = if s.samples > 0 { format!(", n={}", s.samples) } else { String::new() };
            println!("  estimated start in {} ({}{count})", duration::format(s.seconds), s.source);
        }
        if t.minimum_minutes > 0 {
            println!("  minimum billing period {}m", t.minimum_minutes);
        }
        if let Some(vm) = crate::kind::vm::describe(t) {
            crate::kind::vm::print_image(&vm);
        } else if t.worker_vm() {
            if let Some(vm) = reading.as_ref().and_then(|r| r.vm_image.as_ref()) {
                crate::kind::vm::print_image(&serde_json::json!(vm));
            } else {
                println!("  offline worker VM requested  {}", t.image.as_deref().unwrap_or_default());
            }
        }
        if let Some(image) = &t.image
            && t.pinned_container()
        {
            println!("  image {image}");
            if let Some(manifest) = &t.image_manifest {
                let status = match crate::placement::latest(state, name, t).and_then(|r| r.image_cached) {
                    Some(true) => "cached",
                    Some(false) => "download needed",
                    None => "cache unchecked",
                };
                println!("  approved manifest {manifest} ({status})");
            }
            if t.egress.is_none() {
                println!("  network: engine bridge");
            }
        }
        if let Some(minimum) = &t.runtime {
            println!("  minimum runtime: {minimum}");
        }
        if let Some(names) = &t.provider_secrets {
            println!("  provider secrets allowed  {}", names.join(", "));
            if !t.secrets.is_empty() {
                println!("  supplied on every run  {}", t.secrets.join(", "));
            }
        }
        if let Some(hosts) = &t.egress {
            let destinations = if hosts.is_empty() { "none".into() } else { hosts.join(", ") };
            println!("  outbound hosts: {destinations}");
        }
        if t.included_only() {
            println!("  spending: included minutes only");
        }
        if !t.provider_tags.is_empty() {
            println!("  provider {}: {}", t.provider_key(), t.provider_tags.join(" "));
        }
        let tags = t.all_tags().join(" ");
        println!("  tags: {tags}");
        println!("  capabilities: {} {} {}", caps.profile.trust, caps.runtime, caps.features.join(" "));
        if let Some(observed) = crate::placement::observed(state, name, t) {
            println!(
                "  observed tags ({} ago): {}",
                duration::format(time::now_s().saturating_sub(observed.received)),
                observed.inventory.tags().join(" ")
            );
            for offer in &observed.inventory.available {
                println!("  available on demand: {} {}", offer.tool, offer.version);
            }
        } else if caps.has("software") && failure.is_none() {
            println!("  inspect software with xt targets --probe {name}");
        }
        if let Some(r) = reading.as_ref() {
            if let Some(q) = &r.worker_queue {
                if !q.minimum_runtime.host() {
                    println!("  worker minimum runtime: {}", q.minimum_runtime.name());
                }
                if let Some(seconds) = q.yield_seconds {
                    println!("  lent VM, may be preempted after {seconds}s of owner activity");
                }
                let state = if q.draining { "draining, " } else { "" };
                println!("  worker queue: {state}{} waiting, {} offered", q.waiting, q.offered.len());
                if let Some(revision) = &q.roster_revision {
                    println!("  worker roster at last probe: revision {revision}");
                }
            }
            let memory = r.free_memory_bytes.map_or_else(|| "unknown".into(), |n| format!("{} MiB", n >> 20));
            let load = r.load_one.map_or_else(|| "unknown".into(), |l| format!("{l:.1}"));
            println!(
                "  load {load} on {} CPUs, {memory} memory free, {} MiB disk free",
                r.cpus,
                r.free_disk_bytes >> 20
            );
        }
        if matches!(t.backend(), Backend::Machine(_)) {
            for n in 1..=t.capacity() {
                let who = match state.slot_holder(name, n)? {
                    Some(note) => {
                        let mut parts = note.split_whitespace();
                        let (pid, run) = (parts.next().unwrap_or("?"), parts.next().unwrap_or("?"));
                        if crate::lease::is_id(run) {
                            format!("reserved by lease {run}")
                        } else {
                            format!("busy: run {run} (xt pid {pid})")
                        }
                    }
                    None if failure.is_some() => WorkerSlot::Unknown.label().into(),
                    None if let Some(reason) = owner_wait => reason.into(),
                    None if vm_unchecked(t, reading.as_ref()) => {
                        format!("VM availability unknown, check with xt targets --probe {name}")
                    }
                    None if t.owned_worker() => worker_slot(reading.as_ref(), n, t.worker_queue).label().into(),
                    None => "free".into(),
                };
                let last = state
                    .slot_last(name, n)
                    .map(|(ws, when)| {
                        format!(", last ran {ws} {} ago", duration::format(time::now_s().saturating_sub(when)))
                    })
                    .unwrap_or_default();
                println!("  slot {n}: {who}{last}");
            }
        }
    }
    Ok(0)
}

/// Read only the selected billing account, even on hold. Both the CLI
/// and the console deliberately bypass instance settlement.
pub(crate) fn refresh_usage(
    cfg: &Config,
    state: &State,
    name: &String,
    print: bool,
) -> Result<(crate::state::budget::Spending, bool)> {
    let t = cfg.target(name)?;
    let provider = t.provider_name(name);
    if crate::billing::reconciliation(cfg, t, name).is_none() {
        bail!("{name} has no configured usage reconciliation");
    }
    crate::billing::refresh(cfg, state, [name], true)?;
    let report = state.usage_report(cfg, &time::month(time::now_s()))?;
    let current = if let Some(pool) = &t.oracle_pool {
        let balance = report.oracle.get(pool).context("missing compute balance")?;
        if print {
            balance.print(pool);
        }
        balance.source == "usage_api"
    } else {
        let balance = report.allowances.get(&provider).context("missing provider balance")?;
        if print {
            balance.print(&provider);
        }
        balance.source == "bill and ledger"
    };
    Ok((report, current))
}

pub fn usage(cfg: &Config, state: &State, json: bool, period: Option<&str>, refresh: Option<&String>) -> Result<i32> {
    if let Some(name) = refresh {
        let (report, current) = refresh_usage(cfg, state, name, !json)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        return Ok(i32::from(!current));
    }
    let month = time::month(time::now_s());
    if json || period.is_some() {
        let report = state.usage_report(cfg, period.unwrap_or(&month))?;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            report.print();
        }
        return Ok(0);
    }
    // A rented machine's sessions are closed when it is seen stopped: look first.
    for (name, found) in crate::kind::oracle::settle_all(cfg, state) {
        match found {
            Ok(what) => println!("{name}: {what}"),
            Err(e) => println!("{name}: can't read it, so its open session counts at its bound ({e:#})"),
        }
    }
    let summaries = crate::billing::refresh(cfg, state, cfg.targets.keys(), true)?;
    let entries = state.ledger(&month)?;
    let views = crate::run::views(cfg, state)?;
    let spending = state.spending(Some(cfg), &month, false)?;
    println!("{month}, from xt's own record of its runs:");
    let mut providers: Vec<String> = cfg.targets.iter().map(|(n, t)| t.provider_name(n)).collect();
    providers.sort();
    providers.dedup();
    for p in providers {
        let mine: Vec<_> = entries.iter().filter(|e| e.provider == p).collect();
        let secs: u64 = mine.iter().map(|e| e.seconds).sum();
        // + 0.0: an empty f64 sum is -0.0, which would print as "-0".
        let billed: f64 = mine.iter().map(|e| e.billed_minutes).sum::<f64>() + 0.0;
        if p == "own" {
            println!("  own machines: {} runs, {}", mine.len(), duration::format(secs));
            continue;
        }
        if cfg.targets.iter().filter(|(n, t)| t.provider_name(n) == p).all(|(_, t)| t.oracle_pool.is_some()) {
            continue;
        }
        if let Some(v) = views.iter().find(|v| v.pool == p && v.hard_cap) {
            let sessions: Vec<_> = mine.iter().filter(|e| e.core_seconds.is_some()).collect();
            let up: u64 = sessions.iter().map(|e| e.seconds).sum();
            let cores: f64 = sessions.iter().filter_map(|e| e.core_seconds).sum::<f64>() / 3600.0 + 0.0;
            let gbs: f64 = sessions.iter().filter_map(|e| e.gb_seconds).sum::<f64>() / 3600.0 + 0.0;
            let budget = cfg
                .targets
                .iter()
                .filter(|(n, t)| t.provider_name(n) == p)
                .map(|(_, t)| t.allowance())
                .fold(0.0, f64::max);
            let held = v.minutes_left_idle.unwrap_or(0.0) - v.minutes_left.unwrap_or(0.0);
            println!(
                "  {p}: {} runs, {} sessions up {} ({cores:.2} core-hours, {gbs:.2} GB-hours), {} of {} spent at list price, {} left{}",
                mine.len() - sessions.len(),
                sessions.len(),
                duration::format(up),
                v.amount(billed),
                v.amount(budget),
                v.amount((budget - billed).max(0.0)),
                if held > 0.0 { format!(" ({} held by its open session)", v.amount(held)) } else { String::new() }
            );
            continue;
        }
        if let Some(row) = spending.providers.get(&p)
            && (row.warm_pool_minutes > 0.0 || row.warm_pool_held_minutes > 0.0)
        {
            println!(
                "  {p} warm pool  {} billed minutes ({}), {} minutes reserved",
                row.warm_pool_minutes,
                duration::format(row.warm_pool_seconds),
                row.warm_pool_held_minutes
            );
        }
        if let Some(balance) = views.iter().find(|v| v.pool == p).and_then(|v| v.policy.balance.as_ref()) {
            balance.print(&p);
            continue;
        }
        let included = cfg
            .targets
            .iter()
            .filter(|(n, t)| t.provider_name(n) == p)
            .filter_map(|(_, t)| t.included_minutes)
            .fold(0.0_f64, f64::max);
        let held = views.iter().find(|v| v.pool == p).and_then(|v| Some(v.minutes_left_idle? - v.minutes_left?));
        println!(
            "  {p}: {} runs, {billed:.0} minutes counted, {:.0} of {included:.0} included left{}",
            mine.iter().filter(|e| !e.warm_pool).count(),
            (included - billed).max(0.0),
            match held {
                Some(h) if h > 0.0 => format!(" ({h:.0} held back by runs in flight)"),
                _ => String::new(),
            }
        );
    }
    state.usage_report(cfg, &month)?.print();
    for line in summaries {
        println!("{line}");
    }
    let mut asked = Vec::new();
    for (name, t) in &cfg.targets {
        let id = t.provider_name(name);
        if crate::billing::enabled(cfg, &id) {
            continue;
        }
        let Some(billing) = t.billing.clone().filter(|b| !asked.contains(b)) else { continue };
        asked.push(billing.clone());
        let pool = crate::billing::Pool::new(cfg, &id, time::now_s());
        match t.connector().usage(t, &billing, &pool) {
            Ok(bill) => println!("  {}'s bill for {billing}: {}", bill.service, bill.summary),
            Err(_) => println!(
                "  {id}: can't read the bill for {billing}. Check billing access. Routing uses the local ledger."
            ),
        }
    }
    let runs = state.runs()?;
    let live: Vec<&RunMeta> = runs.iter().filter(|m| m.is_live() && state.owner_alive(&m.id)).collect();
    for m in runs.iter().filter(|m| m.ci.is_some() && orphaned(state, m)) {
        println!(
            "  {}: {} cleanup pending on {}. Check with `xt reconcile {}`.",
            m.id,
            if m.target.as_deref().and_then(|n| cfg.targets.get(n)).is_some_and(|t| t.connector().metered_machine()) {
                "Machine"
            } else {
                "CI"
            },
            m.target.as_deref().unwrap_or("?"),
            m.id
        );
    }
    println!("now:");
    for name in cfg.targets.keys() {
        let running =
            live.iter().filter(|m| m.state == RunState::Running && m.target.as_deref() == Some(name.as_str())).count();
        println!("  {name}: {running} running");
    }
    let queued = live.iter().filter(|m| m.state == RunState::Queued).count();
    println!("  queued: {queued}");
    Ok(0)
}

/// Whether a run with this timeout fits on a target's included minutes now (0), only
/// once runs in flight end (1), or not this month (2). A caller that may never pay asks
/// before it gives a run to that target.
/// Whether runs on these targets, one after another, would fit in the included minutes
/// now: each provider's minutes left cover all of its targets' runs together. One
/// timeout is every run's; several are each run's, in the targets' order. 0 if they fit,
/// 1 not now (a target held, or with no free slot, or not until runs in flight end), 2
/// not this month.
pub fn left(cfg: &Config, state: &State, targets: &[String], timeouts: &[String]) -> Result<i32> {
    let timeouts: Vec<u64> = timeouts.iter().map(|t| duration::parse(t)).collect::<Result<_>>()?;
    if timeouts.len() > 1 && timeouts.len() != targets.len() {
        bail!("--timeout: give one, or one per target ({} targets, {} timeouts)", targets.len(), timeouts.len());
    }
    let timeout_of = |i: usize| timeouts.get(i).or(timeouts.first()).copied();
    for t in targets {
        cfg.target(t)?;
    }
    crate::billing::refresh(cfg, state, targets, false)?;
    // Probe locks are exclusive. Serialize availability checks with one
    // another and with allocation, after all provider I/O has finished.
    let views = {
        let _queue = state.queue_lock()?;
        crate::run::views(cfg, state)?
    };
    // Project each requested run separately so a repeated target can
    // spend a ready rental only once. Use the default checkout name.
    let mut views = views;
    let mut requests = Vec::new();
    let workspace = if views.iter().any(|v| !v.policy.rentals.is_empty()) {
        crate::snapshot::find_repo(&std::env::current_dir()?, None)
            .ok()
            .flatten()
            .map(|r| crate::run::sanitize(&r.name()))
    } else {
        None
    };
    let principal = crate::identity::agent::current(state)?.map(|g| g.principal());
    for (i, name) in targets.iter().enumerate() {
        let source = views.iter_mut().find(|v| &v.name == name).context("no such target")?;
        let mut view = source.clone();
        if let Some(slot) = source.policy.rentals.iter().find_map(|(slot, r)| {
            ((!r.bound() || workspace.is_some())
                && r.fits(workspace.as_deref().unwrap_or_default(), principal.as_ref(), timeout_of(i), time::now_s()))
            .then_some(*slot)
        }) {
            view.policy.borrowed = Some(slot);
            source.policy.rentals.remove(&slot);
            println!("{name}: warm rental ready, no additional reservation");
        }
        requests.push(view);
    }
    // Each provider, with its targets' runs and their timeouts.
    type Runs<'a> = Vec<(&'a crate::route::TargetView, Option<u64>)>;
    let mut pools: Vec<(String, Runs)> = Vec::new();
    for (i, t) in requests.iter().enumerate() {
        match pools.iter_mut().find(|(p, _)| *p == t.pool) {
            Some((_, ts)) => ts.push((t, timeout_of(i))),
            None => pools.push((t.pool.clone(), vec![(t, timeout_of(i))])),
        }
    }
    let mut worst = 0;
    for (pool, ts) in pools {
        let names = ts.iter().map(|(t, _)| t.name.as_str()).collect::<Vec<_>>().join(" then ");
        let (t, _) = ts[0];
        if let Some(q) = &t.policy.oracle {
            q.balance.print(&pool);
        }
        if let Some(balance) = &t.policy.balance {
            balance.print(&pool);
        }
        // A held target takes nothing now, whatever it has left: a caller handing out
        // slots goes elsewhere until the hold lapses or is lifted.
        if let Some((t, why)) = ts.iter().find_map(|(t, _)| state.hold_reason(&t.name).map(|r| (t, r))) {
            println!("{}: held ({why}): not now", t.name);
            worst = worst.max(1);
            continue;
        }
        // So does a target with no free slot: a run asked for now would wait in the queue
        // behind the runs in flight, as long as they take, when the caller could go elsewhere.
        if let Some((t, _)) = ts.iter().find(|(t, _)| t.room == 0 && t.policy.borrowed.is_none()) {
            let slots = cfg.target(&t.name)?.capacity();
            println!("{}: busy ({slots} of {slots} slots in use): not now", t.name);
            worst = worst.max(1);
            continue;
        }
        let (Some(left), Some(idle)) = (t.minutes_left, t.minutes_left_idle) else {
            println!("{names}: your own machine; its minutes cost nothing");
            continue;
        };
        if let Some((t, why)) = ts.iter().find_map(|(t, to)| {
            t.job_max_secs.and_then(|max| crate::kind::too_long(max, *to, t.steps_secs)).map(|w| (t, w))
        }) {
            println!("{}: {why}: doesn't fit", t.name);
            worst = 2;
            continue;
        }
        let (need, idle_need) = if let Some(q) = &t.policy.oracle {
            let mut sum = crate::kind::oracle::allowance::Hours::default();
            for (target, to) in &ts {
                sum = sum + target.oracle_units(*to).context("missing Oracle quote")?.1;
            }
            (q.balance.cost(sum, false), q.balance.cost(sum, true))
        } else {
            let amount: f64 = ts.iter().map(|(t, to)| t.need(*to)).sum();
            (amount, amount)
        };
        let mut remaining = left.max(0.0);
        for (target, timeout) in &ts {
            let units = target.need(*timeout);
            if target.minimum_minutes > 0 && target.policy.borrowed.is_none() {
                println!(
                    "{}: minimum billing period {}m, up to {} after rate",
                    target.name,
                    target.minimum_minutes,
                    target.amount(units)
                );
            }
            if let Some(price) = target.policy.price_usd_micros
                && units > remaining
                && !target.hard_cap
            {
                let charge = crate::state::budget::Charge::quote(remaining, price, units);
                println!(
                    "{}: maximum overage ${}.{:06} USD",
                    target.name,
                    charge.reserved / 1_000_000,
                    charge.reserved % 1_000_000
                );
            }
            remaining = (remaining - units).max(0.0);
        }
        let what = match ts.iter().map(|(_, to)| *to).collect::<Vec<_>>().as_slice() {
            [None] => "a run with no timeout".to_string(),
            [Some(s)] => format!("a run with a timeout of {}", duration::format(*s)),
            all if all.iter().all(|to| *to == all[0]) => match all[0] {
                Some(s) => format!("runs with a timeout of {} each", duration::format(s)),
                None => "runs with no timeout".to_string(),
            },
            all => format!(
                "runs with timeouts of {}",
                all.iter().map(|to| to.map_or("none".to_string(), duration::format)).collect::<Vec<_>>().join(" then ")
            ),
        };
        let (word, code) =
            if ts.iter().all(|(t, _)| t.policy.borrowed.is_some()) || !crate::route::over(Some(left), need) {
                ("fits", 0)
            } else if !crate::route::over(Some(idle), idle_need) {
                ("fits once runs in flight end", 1)
            } else {
                ("doesn't fit this month", 2)
            };
        if t.hard_cap {
            let may = if ts.len() == 1 { "may cost" } else { "may cost together" };
            println!(
                "{names}: {} of {pool}'s budget left this month, {} of it held by its open session; {what} {may} {}: {word}",
                t.amount(idle.max(0.0)),
                t.amount((idle - left).max(0.0)),
                t.amount(need),
            );
            worst = worst.max(code);
            continue;
        }
        let may = if ts.len() == 1 { "may use" } else { "may use together" };
        println!(
            "{names}: {:.0} of {pool}'s included minutes left this month, {:.0} of them held back by runs in flight; {what} {may} {need:.0}: {word}",
            idle.max(0.0),
            (idle - left).max(0.0),
        );
        worst = worst.max(code);
    }
    Ok(worst)
}

/// Each token a target needs: where it comes from and its length, never its value.
fn print_tokens(t: &config::Target) -> u32 {
    let mut bad = 0;
    if let Some(app) = &t.github_app {
        print!("GitHub App {} (project only), ", app.client_id);
    }
    for source in t.token_sources() {
        match source.fetch() {
            Ok(tok) => print!("token from {} ({} chars); ", tok.from, tok.value.len()),
            Err(e) => {
                bad += 1;
                print!("{e:#}; ");
            }
        }
    }
    bad
}

pub fn doctor(state: &State) -> Result<i32> {
    let path = config::config_path();
    let cfg = match Config::load() {
        Ok(c) => {
            println!("config: {} ({} targets)", path.display(), c.targets.len());
            c
        }
        Err(e) => {
            println!("config: {e:#}");
            return Ok(1);
        }
    };
    println!("state: {}", state.root.display());
    let mut bad = 0;
    if state.root.join("shims").is_dir() {
        if let Err(e) = crate::shims::switch(state, "status", false) {
            println!("shims: {e:#}");
            bad += 1;
        }
        if let Err(e) = crate::gate::diagnose(state, &cfg) {
            println!("xtd: {e:#}");
            bad += 1;
        }
    }
    for (name, t) in &cfg.targets {
        print!("{name} ({}): ", t.kind.name());
        bad += print_tokens(t);
        if t.connector().capabilities(t).has("software") {
            if let Some(observed) = crate::placement::observed(state, name, t) {
                let tools = &observed.inventory.tools;
                let engines = ["docker", "podman"].into_iter().filter(|k| tools.contains_key(*k)).collect::<Vec<_>>();
                if !engines.is_empty() {
                    print!("container clients detected ({}), ", engines.join(", "));
                }
                if tools.contains_key("xcode") {
                    print!("Xcode detected, ");
                }
            } else {
                print!("inventory available via xt targets --probe {name}, ");
            }
        }
        match t.connector().doctor(&Cx { name, target: t, state }) {
            Ok(what) => println!("{what}"),
            Err(e) => {
                bad += 1;
                println!("{e:#}");
            }
        }
    }
    Ok(if bad == 0 { 0 } else { 1 })
}
