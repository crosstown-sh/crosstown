//! `xt run`: choose a target, wait for room, run, record.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};

use crate::{
    admission::{Demand, Resources},
    cli::{Dirty, RunArgs},
    command, config,
    config::{Config, Kind, Target},
    duration,
    kind::{self, EnvSet, Input, Job, Outcome},
    route::{self, TargetView, Waiter},
    signals::Signals,
    snapshot::{self, Repo, Snapshot, Source},
    state::{
        LedgerEntry, Lock, RunMeta, RunState, State, Ticket,
        ci::{Event, Reservation},
    },
    time,
};

pub const CANNOT_RUN: i32 = 125;
pub const TIMED_OUT: i32 = 124;
pub const CANCELLED: i32 = 130;
pub const REPLACED: i32 = 75;

pub(crate) fn sanitize(name: &str) -> String {
    let s: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect();
    if s.is_empty() || s.starts_with('.') { format!("w{s}") } else { s }
}

/// Why a target can't take this run, or None if it can.
fn refusal(
    t: &Target,
    args: &RunArgs,
    timeout_secs: Option<u64>,
    input: Option<&Input>,
    repo: Option<&Repo>,
    dirty: bool,
    at: Option<&str>,
) -> Option<String> {
    if args.results.needs_reports(t) {
        return Some("--fail-on-test-failures needs --junit or target results".into());
    }
    let caps = t.connector().capabilities(t);
    if let crate::connector::Backend::Executor(exec) = t.backend()
        && let Err(error) = exec.validate_fetch(&args.fetch)
    {
        return Some(error.to_string());
    }
    if t.pinned_guest() {
        if args.tty {
            return Some(format!(
                "{} targets do not offer terminals",
                if t.kind == Kind::Vm || t.worker_vm() { "VM" } else { "container" }
            ));
        }
        for pattern in &args.fetch {
            if let Err(e) = crate::results::paths::Pattern::new(pattern.trim_end_matches('/')) {
                return Some(e.to_string());
            }
        }
    }
    if let Some(gb) = args.min_memory_gb
        && let Some(reason) = t.connector().check_memory(t, gb)
    {
        return Some(reason);
    }
    if let Some(why) = kind::max_job_secs(t).and_then(|max| kind::too_long(max, timeout_secs, kind::steps_secs(t))) {
        return Some(why);
    }
    if !caps.has("keep") && (!args.keep.is_empty() || input.is_some()) {
        return Some("keeps files between runs only on a github target (--keep, --input)".into());
    }
    if let Some(i) = input
        && t.repo.as_deref() != Some(i.repo.as_str())
    {
        return Some(format!("uses another runs repository than {}, where run {} kept its files", i.repo, i.run));
    }
    if args.no_source && !caps.has("no_source") {
        return Some("requires a source tree and cannot use --no-source".into());
    }
    if !args.files.is_empty() {
        if t.tree == Some(config::TreePolicy::Committed) {
            return Some("takes committed work only, and --files is uncommitted".into());
        }
        if !t.in_place() && !t.overlay.is_empty() {
            return Some("adds an overlay outside the --files selection".into());
        }
        if matches!(t.backend(),crate::connector::Backend::Executor(e) if e.uses_scratch_branch())
            && repo.is_some_and(Repo::includes_ci_config)
        {
            return Some("cannot accept workflow configuration in --files".into());
        }
        if t.kind.is_offsite() && args.dirty.is_none() {
            return Some("requires --dirty to send selected files to a provider".into());
        }
    }
    if t.in_place() {
        return match (at, repo) {
            (Some(commit), Some(r)) if r.head.as_deref() != Some(commit) || dirty => {
                Some("runs in place, so only at a clean HEAD".into())
            }
            _ => None,
        };
    }
    if repo.is_none() && !args.no_source {
        return Some(if caps.has("no_source") {
            "requires a Git repository or Jujutsu workspace by default. Use --no-source to skip transfer".into()
        } else {
            "requires a Git repository or Jujutsu workspace".into()
        });
    }
    if at.is_none() && dirty && !caps.has("dirty_tree") {
        return Some("takes committed work only".into());
    }
    if t.kind.is_offsite() && at.is_none() && dirty {
        match args.dirty {
            None => {
                return Some("takes committed work only: commit, pass --ref, or pass --dirty to send changes".into());
            }
            Some(Dirty::Tracked) => match repo.map(|r| r.untracked()) {
                Some(Ok(u)) if !u.is_empty() => {
                    return Some(format!(
                        "takes changes to tracked files only (--dirty=tracked), and this tree has untracked files: {}",
                        u.join(", ")
                    ));
                }
                Some(Err(e)) => return Some(format!("can't list untracked files: {e:#}")),
                _ => {}
            },
            Some(Dirty::All) => {}
        }
    }
    t.token_sources().iter().find_map(|s| s.missing())
}

/// The files an earlier run kept, for --input: it must have ended well on a github
/// target and kept files there.
fn input_from(cfg: &Config, state: &State, run: &str) -> Result<Input> {
    let m = state.read_meta(run).with_context(|| format!("--input {run}"))?;
    if m.state != RunState::Done || m.exit != Some(0) {
        bail!(
            "--input {run}: that run didn't succeed ({}{})",
            m.state,
            m.exit.map(|c| format!(", exit {c}")).unwrap_or_default()
        );
    }
    let remote = state.remote(run);
    let (Some(artifact), Some(github_run)) =
        (remote.get("kept").and_then(|v| v.as_str()), remote.get("github_run").and_then(|v| v.as_u64()))
    else {
        bail!("--input {run}: that run kept no files (--keep)");
    };
    let name = m.target.as_deref().context("the run has no target")?;
    let t = cfg.target(name).with_context(|| format!("--input {run}: its target {name}"))?;
    let repo = t
        .repo
        .clone()
        .filter(|_| t.kind == Kind::Github)
        .with_context(|| format!("--input {run}: {name} isn't a github target"))?;
    Ok(Input { run: run.into(), github_run, artifact: artifact.into(), repo, tree: m.tree })
}

pub(crate) fn terminal_secret(key: &str) -> bool {
    snapshot::looks_secret_name(key)
        || ["ANTHROPIC", "CLAUDE", "OPENAI", "CODEX", "GEMINI", "CURSOR", "AMP_"].iter().any(|p| key.starts_with(p))
}

pub(crate) fn snapshot_options(t: &Target, state: &State) -> Result<snapshot::Options> {
    let executor = matches!(t.backend(), crate::connector::Backend::Executor(e) if e.uses_scratch_branch());
    let mut overlay: BTreeMap<String, std::path::PathBuf> =
        t.overlay.iter().map(|(k, v)| (k.clone(), config::expand_home(v))).collect();
    if let crate::connector::Backend::Executor(exec) = t.backend() {
        exec.prepare_overlay(state, &mut overlay)?;
    }
    Ok(snapshot::Options {
        exclude: if executor { vec![".github/workflows".into(), ".circleci".into()] } else { Vec::new() },
        overlay,
        refuse_secrets: t.kind.is_offsite(),
        intercepted: false,
    })
}

pub fn run(cfg: &Config, state: &State, args: RunArgs, sig: &Signals) -> Result<i32> {
    if !args.files.is_empty() && args.dirty == Some(Dirty::Tracked) {
        bail!("--files selects uncommitted inputs and cannot use --dirty=tracked");
    }
    if let Some(count) = args.shard {
        return crate::shard::run(cfg, state, args, sig, count);
    }
    execute(cfg, state, args, sig, None)
}

pub(crate) fn execute(
    cfg: &Config,
    state: &State,
    args: RunArgs,
    sig: &Signals,
    lease: Option<&crate::lease::Lease>,
) -> Result<i32> {
    match run_inner(cfg, state, args, sig, lease) {
        Err(e) => match crate::proc::halt_of(&e) {
            Some(crate::proc::Halt::Stopped) => Ok(CANCELLED),
            Some(crate::proc::Halt::TimedOut) => {
                eprintln!("xt: timed out preparing the run");
                Ok(TIMED_OUT)
            }
            None => Err(e),
        },
        result => result,
    }
}

/// The owner handed back a disposable offline VM. Keep the original trust,
/// image and command environment, even in a mixed group. Never interpret
/// another alias for that worker as a new destination.
fn retry_destination(first: &Target, other: &Target) -> bool {
    if !first.worker_vm()
        || !(other.worker_vm() || other.kind == Kind::Vm)
        || first.image != other.image
        || first.setup != other.setup
        || first.env != other.env
        || first.pass_env != other.pass_env
    {
        return false;
    }
    if other.kind == Kind::Vm {
        return true;
    }
    match (&first.worker_device, &other.worker_device) {
        (Some(a), Some(b)) => a != b,
        (Some(_), None) => false,
        (None, _) => {
            let host = |t: &Target| {
                t.host.as_deref().map(|h| h.rsplit('@').next().unwrap_or(h).trim_end_matches('.').to_ascii_lowercase())
            };
            host(first) != host(other)
        }
    }
}

fn run_inner(
    cfg: &Config,
    state: &State,
    args: RunArgs,
    sig: &Signals,
    lease: Option<&crate::lease::Lease>,
) -> Result<i32> {
    let principal = crate::identity::agent::current(state)?;
    let timeout = args.timeout.as_deref().map(duration::parse).transpose()?;
    let deadline = match &args.part {
        Some(part) if !args.files.is_empty() => part.source.as_ref().and_then(|s| s.deadline),
        _ => timeout
            .map(|s| Instant::now().checked_add(Duration::from_secs(s)).context("timeout too large"))
            .transpose()?,
    };
    state.prune_runs(14);
    let cwd = match lease {
        Some(l) => l.cwd.clone(),
        None => std::env::current_dir()?,
    };
    let mut repo = match args.part.as_ref().and_then(|part| part.source.as_deref().cloned()) {
        Some(mut pinned) => {
            pinned.deadline = deadline;
            Some(pinned)
        }
        None if args.no_source => None,
        None => Repo::for_run(&cwd, &args.files, deadline)?,
    };
    let line = command::shell_line(&args.command);
    let workspace = sanitize(&match (&args.workspace, &repo) {
        (Some(w), _) => w.clone(),
        (None, Some(r)) => r.name(),
        (None, None) if args.no_source => "machine".into(),
        (None, None) => cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
    });
    args.results.spec(None)?;
    for (flag, paths) in [("--fetch", &args.fetch), ("--keep", &args.keep)] {
        for f in paths {
            if f.is_empty() || f.starts_with('/') || f.split('/').any(|p| p == "..") || f.contains('\n') {
                bail!("{flag} {f:?}: a path relative to the command's directory, without ..");
            }
        }
    }
    if let Some(id) = args.input.as_deref()
        && principal.is_some()
    {
        crate::identity::agent::check_run(state, &state.find_run(id)?)?;
    }
    let input = args.input.as_deref().map(|r| input_from(cfg, state, r)).transpose()?;
    // Naming one target is choosing it, paid or not; auto and groups follow the policy.
    let policy = match &args.paid {
        Some(p) => p.as_str(),
        None if cfg.targets.contains_key(&args.target) => "always",
        None => &cfg.defaults.paid,
    };
    let pay_after = config::paid_after_secs(policy)?;
    let names = cfg.resolve(&args.target)?;
    let ssh_lease = lease.and_then(|l| l.ssh.as_ref());
    let dirty = match &repo {
        _ if ssh_lease.is_some() => ssh_lease.and_then(|s| s.snapshot.as_ref()).is_some_and(|s| s.dirty),
        Some(r) => r.is_dirty()?,
        None => false,
    };
    // A run that starts with files another kept runs on the tree that one was sent, so
    // what it was built from and what it runs against agree, whatever changed since.
    let from_input = args.rev.is_none().then(|| input.as_ref().and_then(|i| i.tree.clone())).flatten();
    let at = match (&args.rev, &from_input, &repo) {
        (Some(rev), _, Some(r)) => match args.part.as_ref().and_then(|part| part.revision.clone()) {
            Some(pinned) => Some(pinned),
            None => Some(r.selector(rev)?),
        },
        (None, Some(tree), Some(r)) => Some(r.resolve(tree).with_context(|| {
            format!("--input {}: the tree it ran isn't in this repository", args.input.as_deref().unwrap_or_default())
        })?),
        (Some(_), _, None) => bail!("--ref needs a Git or Jujutsu repository"),
        _ => None,
    };

    let mut eligible = Vec::new();
    let mut probes = Vec::new();
    let mut refused = Vec::new();
    for name in &names {
        if let Some(g) = &principal {
            let target = cfg.target(name)?;
            if !g.allows(name) || target.kind == Kind::Oracle || (!target.is_own() && !target.kind.metered()) {
                refused.push(format!("{name} outside agent grant or unsupported billing"));
                continue;
            }
            if target.env.keys().any(|k| !g.secret_allowed(k)) {
                refused.push(format!("{name} requires an ungranted secret"));
                continue;
            }
        }
        let t = cfg.target(name)?;
        if let Err(e) = crate::secrets::policy(t, &args.secrets, principal.as_ref(), args.tty) {
            refused.push(format!("{name} {e}"));
            continue;
        }
        if t.provider_secrets.is_some()
            && args.target != *name
            && args.secrets.iter().any(|key| !t.secrets.contains(key))
        {
            refused.push(format!("{name} requires an explicit -t for additional provider secrets"));
            continue;
        }
        if t.uses_worker() && args.target != *name && args.secrets.iter().any(|key| !t.secrets.contains(key)) {
            refused.push(format!("{name} requires an explicit -t for additional worker secrets"));
            continue;
        }
        let caps = t.connector().capabilities(t);
        let labels = match caps.match_needs(&args.need, &t.all_tags()) {
            Ok(labels) => labels,
            Err(missing) => {
                refused.push(format!("{name} hasn't the tag {missing}"));
                continue;
            }
        };
        match refusal(t, &args, timeout, input.as_ref(), repo.as_ref(), dirty, at.as_deref()) {
            None => {
                if t.github_app.is_some()
                    && let Err(e) = kind::github_app::project(t, repo.as_ref().context("missing project")?, &cwd)
                {
                    refused.push(format!("{name} {e}"));
                    continue;
                }
                probes.push(labels);
                eligible.push(name.clone());
            }
            Some(why) => refused.push(format!("{name} {why}")),
        }
    }
    if eligible.is_empty() {
        bail!("no target can take this run: {}", refused.join("; "));
    }
    // A run that may never pay, where every target it may use has spent this month's
    // included minutes past what the run may bill, is refused now: it would only wait
    // for next month. So is any run whose every target is a budget it could pass.
    let class = crate::classify::explicit(&args.command).class;
    let mut demand =
        Demand::new(class, Resources::parse(&args.need)?, &workspace, &line, repo.as_ref().map_or("", |r| &r.rel));
    if let Some(g) = &principal {
        g.stamp(&mut demand);
    }
    let me = Waiter {
        move_after_us: None,
        demand: demand.clone(),
        order_us: 0,
        id: String::new(),
        eligible: eligible.clone(),
        pay_after_us: pay_after,
        workspace: workspace.clone(),
        timeout_secs: timeout,
    };
    crate::billing::refresh(
        cfg,
        state,
        eligible.iter().filter(|name| cfg.targets[*name].oracle_pool.is_some()),
        false,
    )?;
    if let Some(why) = route::never_this_month(&views(cfg, state)?, &me) {
        bail!("no target can take this run: {why}");
    }

    // The tree is fixed now, at the request, not when a slot frees.
    demand.selectors = args.need.clone();
    let mut snapshots: BTreeMap<String, Snapshot> = BTreeMap::new();
    let mut snapshot_of: BTreeMap<String, String> = BTreeMap::new();
    let selection = crate::software::Selection::new(&args.need, &args.command)?;
    for (name, labels) in eligible.iter().zip(probes) {
        let t = cfg.target(name)?;
        if args.no_source {
            if let Some(ssh) = ssh_lease {
                ssh.verify(t)?;
            }
            demand.require_tools(name, selection.without_source()?, labels, t.in_place(), deadline)?;
            continue;
        }
        if t.in_place() {
            let root = repo.as_ref().map_or(cwd.as_path(), |r| r.root.as_path());
            demand.require_tools(name, selection.local(root)?, labels, true, deadline)?;
            if let Some(snapshot) = repo.as_ref().and_then(Repo::file_snapshot) {
                snapshots.insert(name.clone(), snapshot);
                snapshot_of.insert(name.clone(), name.clone());
            }
            if let Some(cache) = crate::affinity::local(t, root) {
                demand.cache_keys.insert(name.clone(), cache);
            }
            continue;
        }
        let r = repo.as_ref().context("no repository")?;
        if let Some(ssh) = ssh_lease {
            ssh.verify(t)?;
            let snapshot = ssh.snapshot.as_ref().context("missing lease checkout")?;
            anyhow::ensure!(ssh.rel == r.rel, "lease repository root changed");
            if let Some(cache) = crate::affinity::snapshot(t, r, &snapshot.commit) {
                demand.cache_keys.insert(name.clone(), cache);
            }
            demand.require_tools(name, selection.snapshot(r, &snapshot.commit)?, labels, false, deadline)?;
            snapshots.insert(name.clone(), snapshot.clone());
            snapshot_of.insert(name.clone(), name.clone());
            continue;
        }
        let mut opts = snapshot_options(t, state)?;
        opts.refuse_secrets |= args.dirty.is_some() || !t.secrets.is_empty() || !args.secrets.is_empty();
        // A provider takes committed work unless --dirty said otherwise.
        let source = match (&at, &r.head) {
            (Some(c), _) => Source::Ref(c),
            (None, Some(h)) if t.kind.is_offsite() && !dirty => Source::Ref(h),
            _ => Source::WorkingTree { untracked: !(t.kind.is_offsite() && args.dirty == Some(Dirty::Tracked)) },
        };
        let key = format!("{:?}|{:?}|{}|{:?}", opts.overlay, opts.exclude, opts.refuse_secrets, source);
        if !snapshots.contains_key(&key) {
            let make = || r.snapshot(source, &opts).with_context(|| format!("for {name}"));
            let snap = match &args.part {
                Some(part) => part.snapshot(&key, make)?,
                None => make()?,
            };
            snapshots.insert(key.clone(), snap);
        }
        if snapshots[&key].dirty && t.tree == Some(config::TreePolicy::Committed) {
            bail!("target {name} takes committed work only");
        }
        if !t.kind.metered()
            && let Some(cache) = crate::affinity::snapshot(t, r, &snapshots[&key].commit)
        {
            demand.cache_keys.insert(name.clone(), cache);
        }
        if t.connector().capabilities(t).has("software") {
            demand.require_tools(name, selection.snapshot(r, &snapshots[&key].commit)?, labels, false, deadline)?;
        }
        snapshot_of.insert(name.clone(), key);
    }

    crate::software::managed::local(cfg, state, &mut demand, deadline);
    // Queueing for a slot has always been separate from the command timeout.
    // Carry only the remaining budget across that wait.
    crate::proc::check(deadline)?;
    let mut remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
    let mut retry_of: Option<String> = None;
    loop {
        // Each attempt owns its own lock until its final record is written.
        let (id, _owner) = state.reserve_run()?;
        let now = time::now_us();
        let rel = repo.as_ref().map(|r| r.rel.clone()).unwrap_or_default();
        let mut meta = RunMeta {
            account: crate::state::budget::account(cfg, state, principal.as_ref().map(|g| g.issuer.as_str()))?,
            retry_of: retry_of.clone(),
            retry_preempted: args.retry_preempted && retry_of.is_none(),
            shard: args.part.as_ref().map(|p| p.shard.clone()),
            lease: lease.map(|l| l.id.clone()),
            expires_us: lease.map(|l| l.expires_us),
            demand: demand.clone(),
            id: id.clone(),
            pid: std::process::id(),
            state: RunState::Queued,
            workspace: workspace.clone(),
            commit: ssh_lease.map_or_else(
                || at.clone().or_else(|| repo.as_ref().and_then(|r| r.head.clone())),
                |ssh| ssh.head.clone(),
            ),
            no_source: args.no_source,
            dirty: at.is_none() && dirty,
            files: repo.as_ref().and_then(Repo::file_summary),
            cwd: cwd.display().to_string(),
            dir: rel.clone(),
            command: line.clone(),
            created: now / 1_000_000,
            created_us: Some(now),
            ..Default::default()
        };
        if let Some(parent) = &retry_of {
            crate::state::request::link_retry(parent, &id)?;
        } else if args.part.is_none() {
            crate::state::request::link(&id)?;
        }
        state.create_run(&meta)?;
        if let Some(parent) = &retry_of {
            eprintln!("xt: owner reclaimed the VM for {parent}. Queued one authorised retry as {id}.");
        }
        if args.part.is_some() {
            crate::signals::watch_part(state.run_dir(&id).join("shard-stop"));
        }
        let ticket = Ticket {
            recovering: Default::default(),
            demand: demand.clone(),
            refused: refused.clone(),
            id: id.clone(),
            pid: std::process::id(),
            order_us: now,
            eligible: eligible.clone(),
            pay_after_us: pay_after.map(|s| now + s * 1_000_000),
            workspace: workspace.clone(),
            key: retry_of
                .as_ref()
                .map_or_else(|| request_key(&cwd, &line, &args, &workspace, &eligible), |id| format!("retry-{id}")),
            timeout_secs: timeout,
        };

        let turn = if let Some(l) = lease {
            crate::lease::claim(cfg, state, l, ticket, &mut meta)
        } else {
            wait_turn(
                cfg,
                state,
                ticket,
                &mut meta,
                sig,
                Waiting::Direct { quiet: args.quiet, ask: policy.trim() == "ask" },
                |name| snapshot_of.get(name).and_then(|key| snapshots.get(key)).map(|s| s.commit.clone()),
            )
        };
        let (name, slot, mut lock) = match turn {
            Err(e) => {
                finish(state, &mut meta, RunState::Failed, None, CANNOT_RUN)?;
                return Err(e);
            }
            Ok(Turn::Joined(_) | Turn::Offer(..)) => unreachable!("only shims can join"),
            Ok(Turn::Got(name, slot, lock)) => (name, slot, lock),
            Ok(Turn::Cancelled) => return finish(state, &mut meta, RunState::Cancelled, None, CANCELLED),
            Ok(Turn::Refused(why)) => {
                eprintln!("xt: no target can take this run now: {why}");
                return finish(state, &mut meta, RunState::Refused, None, CANNOT_RUN);
            }
            Ok(Turn::Replaced) => {
                if !args.quiet {
                    eprintln!("xt: replaced by a newer request for the same command");
                }
                return finish(state, &mut meta, RunState::Replaced, None, REPLACED);
            }
        };
        crate::identity::agent::watch(state, principal.as_ref());
        let mut deadline = remaining.map(|d| Instant::now() + d);
        if let Some(l) = lease {
            let end = Instant::now() + Duration::from_micros(l.expires_us.saturating_sub(time::now_us()));
            deadline = Some(deadline.map_or(end, |d| d.min(end)));
        }
        if let Some(repo) = &mut repo {
            repo.deadline = deadline;
        }
        let target = cfg.target(&name)?;
        if target.connector().metered_machine() || target.job_provider.is_some() {
            let limit = meta.limit_secs.context("missing machine lifetime")?;
            let command = limit.saturating_sub(kind::steps_secs(target));
            let cap = Instant::now() + Duration::from_secs(command);
            deadline = Some(deadline.map_or(cap, |d| d.min(cap)));
        }
        // Do not overwrite the last owner's note until cleanup has succeeded.
        let mut prepare = || -> Result<_> {
            reap_previous(cfg, state, &name, slot, &lock, args.quiet)?;
            if target.in_place() && lease.is_none() {
                crate::state::local::intend(state, &id)?;
            }
            lock.write_note(&format!("{} {} {}\n", std::process::id(), id, time::now_s()))?;
            let snap = snapshot_of.get(&name).and_then(|k| snapshots.get(k));
            if !args.quiet {
                let what = match (snap, &meta.commit) {
                    _ if meta.no_source => " (no source)".into(),
                    _ if let Some(files) = &meta.files => format!(" ({} selected, {} bytes)", files.count, files.bytes),
                    (Some(_), _) if from_input.is_some() => {
                        format!(" ({}'s tree)", args.input.as_deref().unwrap_or_default())
                    }
                    (Some(s), Some(c)) if s.dirty => format!(" ({} with changes)", short(c)),
                    (_, Some(c)) => format!(" ({})", short(c)),
                    _ => String::new(),
                };
                eprintln!("xt: run {id} on {name} slot {slot}{what}");
            }

            let (slot_dir, work_dir) = target.workspace_paths(state, &name, &workspace, slot)?;
            let mut env = command_env(
                target,
                if ssh_lease.is_some() && args.tty { None } else { Some((&args.env, principal.as_ref())) },
                &[
                    ("XT_RUN", id.clone()),
                    ("XT_TARGET", name.clone()),
                    ("XT_SLOT", slot.to_string()),
                    ("XT_WORKSPACE", workspace.clone()),
                    ("XT_COMMIT", meta.commit.clone().unwrap_or_default()),
                    ("XT_DIRTY", if meta.dirty { "1" } else { "0" }.into()),
                ],
                slot,
                &slot_dir,
                &work_dir,
                &id,
            )?;
            let current = crate::identity::agent::current(state)?;
            anyhow::ensure!(current == principal, "agent grant changed while waiting");
            crate::secrets::deliver(target, &args.secrets, current.as_ref(), args.tty, &mut env)?;
            if let Some(s) = &meta.shard {
                env.literal.push(("XT_SHARD".into(), s.index.to_string()));
                env.literal.push(("XT_SHARDS".into(), s.total.to_string()));
            }
            if let Some(l) = lease {
                env.literal.push(("XT_LEASE".into(), l.id.clone()));
            }
            if target.in_place()
                && let Some(key) = parallelism(&meta, &args.command)
                && !target.env.contains_key(key)
            {
                env.literal.push((key.into(), "1".into()));
            }
            let out = args.out.clone().unwrap_or_else(|| cwd.join("xt-out").join(&id));
            let log = Arc::new(Mutex::new(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(state.log_path(&id))
                    .context("can't open the run's log")?,
            ));
            let copy = match &repo {
                Some(r) if target.in_place() => r.local_copy()?,
                _ => None,
            };
            let mut results = args.results.spec(Some(target))?;
            results.prepare(cfg, target, &id)?;
            Ok((env, log, out, snap, copy, results))
        };
        let (env, log, out, snap, local_copy, results) = match prepare() {
            Ok(inputs) => inputs,
            Err(e) => {
                finish(state, &mut meta, RunState::Failed, None, CANNOT_RUN)?;
                return Err(e);
            }
        };
        let job = Job {
            toolchains: &meta.toolchains,
            startup: crate::placement::startup::Clock::new(),
            results,
            lease,
            tty: args.tty,
            session: lease.is_some_and(|l| l.session.is_some()),
            cache_key: meta.demand.cache_keys.get(&name).map(String::as_str),
            id: &id,
            target_name: &name,
            target,
            slot,
            workspace: &workspace,
            repo: repo.as_ref().filter(|_| local_copy.is_none()),
            no_source: args.no_source,
            snapshot: snap,
            cwd: local_copy.as_ref().map_or(cwd.as_path(), |copy| copy.path()),
            rel: &rel,
            line: &line,
            env: &env,
            fetch: &args.fetch,
            keep: &args.keep,
            input: input.as_ref(),
            out: &out,
            deadline,
            timeout_secs: timeout,
            min_memory_gbs: args.min_memory_gb,
            state,
            log,
            quiet: args.quiet,
        };
        let started = Instant::now();
        let result = crate::connector::execute(&job, sig).map(|o| crate::results::finish(&job, o));
        if target.in_place() {
            // Keep the running record and slot note until the group is proven gone.
            crate::state::local::reconcile(state, &id)?;
        }
        if target.kind == Kind::Container
            && let Err(e) = kind::container::recover(state, &id, target)
        {
            if let Err(error) = &result {
                eprintln!("xt: {error:#}");
            }
            eprintln!("xt: container cleanup pending for {id}, slot reserved. Retry with xt cancel {id}: {e:#}");
            return Ok(match result {
                Ok(Outcome::Exited(code)) => code,
                Ok(Outcome::TimedOut) => TIMED_OUT,
                Ok(Outcome::Cancelled) => CANCELLED,
                _ => CANNOT_RUN,
            });
        }
        if target.uses_worker() && (!target.kind.metered() || meta.warm_parent.is_some()) {
            use crate::state::ssh::{Execution, Phase};
            let record = Execution::load(state, &id, target)?.context("missing worker record")?;
            match record.phase {
                Phase::Prepared => Execution::transition(state, &id, target, Phase::Discharged)?,
                Phase::Intended | Phase::Unresolved => {
                    if record.phase == Phase::Intended {
                        Execution::transition(state, &id, target, Phase::Unresolved)?;
                    }
                    if let Err(e) = &result {
                        eprintln!("xt: {e:#}");
                    }
                    eprintln!("xt: worker cleanup pending for {id}, slot reserved. Retry with `xt cancel {id}`.");
                    return Ok(match result {
                        Ok(Outcome::Cancelled) => CANCELLED,
                        Ok(Outcome::TimedOut) => TIMED_OUT,
                        Err(e) if crate::proc::halt_of(&e) == Some(crate::proc::Halt::TimedOut) => TIMED_OUT,
                        Err(e) if crate::proc::halt_of(&e) == Some(crate::proc::Halt::Stopped) => CANCELLED,
                        _ => CANNOT_RUN,
                    });
                }
                Phase::Discharged => (),
            }
        }
        if target.probes_worker() {
            crate::placement::invalidate(state, &name);
        }
        let secs = started.elapsed().as_secs();
        let _ = state.set_slot_last(&name, slot, &workspace, meta.demand.cache_keys.get(&name));
        let took = duration::format(secs);
        let (word, exit, code) = match result {
            Ok(Outcome::Exited(c)) => (RunState::Done, Some(c), c),
            Ok(Outcome::Cancelled) => (RunState::Cancelled, None, CANCELLED),
            Ok(Outcome::TimedOut) => (RunState::Timeout, None, TIMED_OUT),
            Err(e) => match crate::proc::halt_of(&e) {
                Some(crate::proc::Halt::Stopped) => (RunState::Cancelled, None, CANCELLED),
                Some(crate::proc::Halt::TimedOut) => (RunState::Timeout, None, TIMED_OUT),
                None if e.is::<kind::ssh::Preempted>() => (RunState::Preempted, None, CANNOT_RUN),
                None if e.downcast_ref::<kind::oracle::Unavailable>().is_some() => {
                    eprintln!("xt: {e:#}");
                    (RunState::Unavailable, None, kind::oracle::UNAVAILABLE)
                }
                None if kind::ResultsUnreachable::found_in(&e) => {
                    eprintln!("xt: {e:#}");
                    (RunState::Unreachable, None, CANNOT_RUN)
                }
                None => {
                    eprintln!("xt: {e:#}");
                    (RunState::Failed, None, CANNOT_RUN)
                }
            },
        };
        if !args.quiet {
            match word {
                RunState::Done => eprintln!("xt: run {id} exited {code} after {took}"),
                RunState::Timeout => eprintln!("xt: run {id} timed out after {took}"),
                RunState::Preempted if meta.retry_preempted => eprintln!("xt: run {id} preempted after {took}"),
                RunState::Preempted => eprintln!(
                    "xt: run {id} preempted after {took}. The owner reclaimed the VM. Check partial work before retrying."
                ),
                RunState::Unreachable => eprintln!(
                    "xt: run {id} results unreachable after {took}. Its job ended: its log and exit code are with the provider."
                ),
                other => eprintln!("xt: run {id} {other} after {took}"),
            }
            if !args.fetch.is_empty() && job.fetch_dir().exists() {
                eprintln!("xt: fetched files are in {}", job.fetch_dir().display());
            }
        }
        if let Some(reservation) = &meta.ci {
            state.record_ci(&id, Event::Finished(word, exit))?;
            let record = state.dispatch(&id)?.context("missing provider dispatch record")?;
            let Some(seconds) = record.seconds() else {
                eprintln!(
                    "xt: run {id} still has an unconfirmed {} charge. Slot and minutes reserved. Check with `xt reconcile {id}`.",
                    if target.connector().metered_machine() {
                        "machine"
                    } else if target.job_provider.is_some() {
                        "executor"
                    } else {
                        "CI"
                    }
                );
                // Preserve the caller's exit code, even when settlement must wait.
                return Ok(code);
            };
            state.settle_ci(&meta, reservation, seconds)?;
            if record.open_branch().is_some() {
                eprintln!("xt: slot reserved for scratch branch cleanup. Check with `xt reconcile {id}`.");
                return Ok(code);
            }
        } else {
            // A rented machine is billed by its session, never again by its runs.
            state.ledger_add(&LedgerEntry {
                warm_pool: false,
                warm_parent: meta.warm_parent.clone(),
                unpriced: false,
                account: meta.account.clone(),
                principal: meta.demand.principal.clone(),
                usd_micros: 0,
                run: id.clone(),
                target: name.clone(),
                provider: target.provider_name(&name),
                seconds: secs,
                billed_minutes: 0.0,
                core_seconds: None,
                session_started: None,
                gb_seconds: None,
            })?;
        }
        let startup = job.startup.observation(job.target_name, job.target);
        let code = finish_job(state, &mut meta, word, exit, code, startup)?;
        lock.clear_note()?;

        // Only a checked handback receipt reaches this state. Uncertain cleanup,
        // lost transport, ordinary exit 125 and failed settlement all stop above.
        if word != RunState::Preempted || !meta.retry_preempted {
            return Ok(code);
        }
        if sig.stop().is_some() {
            return Ok(CANCELLED);
        }
        crate::proc::check(deadline)?;
        anyhow::ensure!(crate::identity::agent::current(state)? == principal, "agent grant changed before retry");
        eligible.retain(|candidate| {
            candidate != &name
                && retry_destination(target, &cfg.targets[candidate])
                && snapshot_of.get(candidate) == snapshot_of.get(&name)
        });
        if eligible.is_empty() {
            eprintln!("xt: run {id} preempted. No other eligible VM with the same image, setup and inputs. No retry.");
            return Ok(code);
        }
        refused.push(format!("{name} returned to its owner after run {id}"));
        remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        retry_of = Some(id);
        // Drop the old slot and owner locks before queuing again. Keep the
        // original snapshot objects, including temporary archives, alive.
    }
}

/// What makes two requests the same job, so a newer one may replace a waiting
/// older one: everything but the moment its snapshot was taken.
fn request_key(cwd: &std::path::Path, line: &str, args: &RunArgs, workspace: &str, eligible: &[String]) -> String {
    let mut need = args.need.clone();
    need.sort();
    let mut env = args.env.clone();
    env.sort();
    let mut key = serde_json::json!({
        "cwd": cwd, "line": line, "target": args.target, "ref": args.rev, "dirty": args.dirty, "files":args.files, "no_source":args.no_source,
        "need": need, "min_memory_gb": args.min_memory_gb, "env": env, "secrets":args.secrets, "results":args.results, "fetch": args.fetch, "keep": args.keep, "input": args.input, "out": args.out, "timeout": args.timeout,
        "shard": args.part.as_ref().map(|p| &p.shard), "paid": args.paid, "workspace": workspace, "eligible": eligible,
    });
    // Preserve the established key for ordinary calls sharing an older queue.
    if args.retry_preempted {
        key["retry_preempted"] = true.into();
    }
    key.to_string()
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(10)]
}

fn finish(state: &State, meta: &mut RunMeta, next: RunState, exit: Option<i32>, code: i32) -> Result<i32> {
    finish_job(state, meta, next, exit, code, None)
}
fn finish_job(
    state: &State,
    meta: &mut RunMeta,
    next: RunState,
    exit: Option<i32>,
    code: i32,
    startup: Option<crate::placement::startup::Observation>,
) -> Result<i32> {
    state.transition(meta, next, |m| {
        m.exit = exit;
        if next == RunState::Done {
            m.startup = startup.map(|mut s| {
                s.millis = s.millis.saturating_add(m.wake_ms.unwrap_or_default());
                s
            });
        }
        Ok(())
    })?;
    Ok(code)
}

fn parallelism<S: AsRef<std::ffi::OsStr>>(meta: &RunMeta, args: &[S]) -> Option<&'static str> {
    let warning = meta.claim.as_ref()?.pressure_warning;
    let first = std::path::Path::new(args.first()?.as_ref());
    let tool = if args.len() == 1 { std::path::Path::new(first.to_str()?.split_whitespace().next()?) } else { first };
    crate::relief::parallelism(tool, meta.demand.class, warning)
}

fn command_env(
    t: &Target,
    extra: Option<(&[String], Option<&crate::identity::agent::Grant>)>,
    xt: &[(&str, String)],
    slot: u32,
    slot_dir: &str,
    work_dir: &str,
    run: &str,
) -> Result<EnvSet> {
    let mut env = EnvSet::default();
    for (k, v) in xt {
        env.literal.push((k.to_string(), v.clone()));
    }
    if !t.in_place() {
        let patterns: Vec<&String> = t.pass_env.iter().chain(extra.map(|v| v.0).unwrap_or_default()).collect();
        for (k, v) in std::env::vars_os() {
            let Ok(k) = k.into_string() else { continue };
            if extra.is_none() && (k.starts_with("XT_") || k == "PATH" || terminal_secret(&k)) {
                continue;
            }
            if config::valid_env_name(&k) && config::passes(&patterns, &k) {
                if extra.and_then(|v| v.1).is_some_and(|g| !g.secret_allowed(&k)) {
                    bail!("agent may not pass {k}");
                }
                if t.provider_secrets.as_ref().is_some_and(|allowed| allowed.contains(&k)) {
                    bail!("cannot forward {k} from the caller, it is reserved for a provider secret");
                }
                if t.machine.as_ref().is_some_and(|m| m.env.contains(&k) || snapshot::looks_secret_name(&k)) {
                    bail!("cannot pass credential {k} to an external machine");
                }
                if t.job_provider.as_ref().is_some_and(|s| s.env.contains(&k) || snapshot::looks_secret_name(&k)) {
                    bail!("cannot pass credential {k} to an external executor");
                }
                if t.kind.is_executor() && snapshot::looks_secret_name(&k) {
                    bail!(
                        "won't pass {k} to a {} runner: it looks like a secret, and anyone who can read the runs repository sees what's passed",
                        t.kind.name()
                    );
                }
                env.literal.push((k, v.into_string().map_err(|_| anyhow::anyhow!("non UTF-8 environment value"))?));
            }
        }
    }
    env.expanding.push(("XT_SLOT_DIR".into(), slot_dir.into()));
    for (k, v) in &t.env {
        let v = v
            .replace("{slot_dir}", slot_dir)
            .replace("{cache_dir}", slot_dir)
            .replace("{work_dir}", work_dir)
            .replace("{run}", run)
            .replace("{slot}", &slot.to_string());
        env.expanding.push((k.clone(), v));
    }
    Ok(env)
}

/// If the slot's last run lost its xt, stop what that run left before this one
/// starts: a slot must never run two things at once.
pub(crate) fn reap_previous(
    cfg: &Config,
    state: &State,
    target: &str,
    slot: u32,
    lock: &Lock,
    quiet: bool,
) -> Result<()> {
    let note = lock.note()?;
    if note.is_empty() {
        return Ok(());
    }
    let prev = note
        .split_whitespace()
        .nth(1)
        .filter(|id| id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .with_context(|| format!("{target} slot {slot}: invalid previous run note"))?;
    let m = state.read_meta(prev).with_context(|| format!("{target} slot {slot}: can't verify run {prev}"))?;
    if m.state != RunState::Running || m.target.as_deref() != Some(target) || m.slot != Some(slot) {
        if !m.is_live() {
            return Ok(());
        }
        bail!("{target} slot {slot}: previous run {prev} doesn't match the slot");
    }
    if !quiet {
        eprintln!("xt: {target} slot {slot}'s last run {prev} lost its xt; stopping what it left");
    }
    crate::reap::reap(cfg, state, &m).with_context(|| format!("{target} slot {slot}: couldn't stop run {prev}"))
}

pub(crate) enum Turn {
    Got(String, u32, Lock),
    Offer(String, u32, Lock),
    Joined(String),
    Cancelled,
    Replaced,
    /// It may never pay, and no target it may use has the minutes this month.
    Refused(String),
}

/// What a run on this target may bill at most, in seconds of its runner: a provider's
/// job limit, else the timeout. None for your own machines and for a run without one.
fn limit_on(t: &Target, timeout_secs: Option<u64>) -> Option<u64> {
    if t.is_own() {
        None
    } else if let Some(max) = kind::max_job_secs(t) {
        Some(kind::job_limit_secs(max, timeout_secs, kind::steps_secs(t)))
    } else {
        timeout_secs
    }
}

/// Read runs before the ledger. A finishing run writes the ledger before
/// changing state, so we can see both records but can never miss both.
pub(crate) fn views(cfg: &Config, state: &State) -> Result<Vec<TargetView>> {
    views_for(cfg, state, &state.runs()?)
}

struct Pools {
    billed: BTreeMap<String, f64>,
    held: BTreeMap<String, f64>,
    balances: BTreeMap<String, crate::billing::Balance>,
}

pub(crate) fn allowances(cfg: &Config, state: &State) -> Result<BTreeMap<String, crate::billing::Balance>> {
    Ok(pools(cfg, state, &state.runs()?, time::now_s())?.balances)
}

fn pools(cfg: &Config, state: &State, runs: &[RunMeta], now: u64) -> Result<Pools> {
    let entries = state.ledger(&time::month(now))?;
    let mut billed = BTreeMap::new();
    let mut settled = BTreeSet::new();
    for e in entries {
        *billed.entry(e.provider).or_insert(0.0) += e.billed_minutes;
        if e.core_seconds.is_none() {
            settled.insert(e.run);
        }
    }
    let mut held = kind::oracle::held(cfg, state);
    for m in runs {
        let (Some(name), Some(limit), Some(started)) = (&m.target, m.limit_secs, m.started) else { continue };
        if m.warm_parent.is_some() || m.state != RunState::Running || settled.contains(&m.id) {
            continue;
        }
        if let Some(ci) = &m.ci {
            // A timeout is not a receipt. Keep the original pool and rate even
            // across config edits, a queued job, a lost reply or a dead caller.
            *held.entry(ci.provider.clone()).or_default() += ci.units(limit);
        } else if let Ok(t) = cfg.target(name)
            && t.kind != Kind::Oracle
            && (t.kind.is_executor() || now < started.saturating_add(limit))
        {
            *held.entry(t.provider_name(name)).or_default() += limit.div_ceil(60) as f64 * t.rate();
        }
    }
    let balances = crate::billing::balances(cfg, state, now, &billed, &held)?;
    Ok(Pools { billed, held, balances })
}

fn views_for(cfg: &Config, state: &State, runs: &[RunMeta]) -> Result<Vec<TargetView>> {
    let now = time::now_s();
    let Pools { billed, held, balances } = pools(cfg, state, runs, now)?;
    let compute = kind::oracle::allowance::balances(cfg, state, runs, now)?;
    let mut out = Vec::new();
    for (name, t) in &cfg.targets {
        let changing = if let Some(login) = &t.login { login.fence(state)?.is_none() } else { false };
        let held_target = changing || state.hold_reason(name).is_some();
        let free =
            if held_target { BTreeSet::new() } else { state.free_slots(name, t.capacity())?.into_iter().collect() };
        let room = free.len() as u32;
        let last: BTreeMap<_, _> = (1..=t.capacity())
            .filter_map(|n| {
                state.slot_last(name, n).map(|(ws, when)| {
                    let key = if t.cache_key_files.is_empty() { None } else { state.slot_key(name, n) };
                    (n, (ws, key, when))
                })
            })
            .collect();
        let warm = last.values().map(|(ws, _, _)| ws.clone()).collect();
        let pool = t.provider_name(name);
        let balance = balances.get(&pool).cloned();
        let used = balance.as_ref().map(|v| v.used).or_else(|| billed.get(&pool).copied()).unwrap_or_default();
        let mut idle = (!t.is_own()).then(|| t.allowance() - used);
        let mut available = idle.map(|m| m - held.get(&pool).copied().unwrap_or(0.0));
        let oracle = t.oracle_pool.as_ref().and_then(|id| compute.get(id)).map(|b| {
            idle = Some(b.budget - b.estimated_charge);
            available = Some(b.budget - b.estimated_charge - b.held);
            kind::oracle::allowance::Quote::new(t, b.clone())
        });
        let pool = t.oracle_pool.as_ref().map_or(pool, |id| format!("oracle/{id}"));
        out.push(TargetView {
            policy: route::Policy {
                oracle,
                rentals: crate::external::pool::available(state, runs, name, t)?,
                toolchains: t.toolchains,
                balance,
                startup: crate::placement::startup::estimate(name, t, runs, now),
                price_usd_micros: t.price_per_minute.as_deref().map(crate::identity::agent::usd).transpose()?,
                included_only: t.included_only(),
                tags: t.all_tags(),
                agent_wait_us: t
                    .agent_max_wait
                    .as_deref()
                    .map(duration::parse)
                    .transpose()?
                    .unwrap_or(600)
                    .saturating_mul(1_000_000),
                held: held_target,
                free,
                last,
                local: t.shares_host_resources(),
                ..Default::default()
            },
            name: name.clone(),
            room,
            own: t.is_own(),
            persistent: t.is_persistent(),
            minutes_left: available,
            minutes_left_idle: idle,
            minute_rate: t.rate(),
            minimum_minutes: t.minimum_minutes,
            job_max_secs: kind::max_job_secs(t),
            steps_secs: kind::steps_secs(t),
            hard_cap: t.hard_cap(),
            currency: (t.kind == Kind::Oracle).then(|| t.currency.clone().unwrap_or_default()),
            pool,
            priority: t.priority,
            warm,
        });
    }
    Ok(out)
}

pub(crate) struct Plan {
    pub targets: Vec<TargetView>,
    pub tickets: Vec<Ticket>,
    pub waiters: Vec<Waiter>,
    pub given: BTreeMap<String, route::Decision>,
}

/// Shared by the service's queue and the final slot claim. The caller
/// holds queue.lock, and no provider or SSH calls are made under it.
pub(crate) fn plan(cfg: &Config, state: &State, console: crate::availability::Console) -> Result<Plan> {
    let mut tickets = state.tickets()?;
    let runs = state.runs()?;
    let mut targets = views_for(cfg, state, &runs)?;
    crate::placement::apply(console, cfg, state, &runs, &mut tickets, &mut targets, None)?;
    let delay = cfg.intercept.delay_us()?;
    let waiters: Vec<Waiter> = tickets
        .iter()
        .map(|t| Waiter {
            move_after_us: (t.key.starts_with("shim-") && t.eligible.len() > 1).then_some(delay),
            order_us: t.order_us,
            demand: t.demand.clone(),
            id: t.id.clone(),
            eligible: t.eligible.clone(),
            pay_after_us: t.pay_after_us,
            workspace: t.workspace.clone(),
            timeout_secs: t.timeout_secs,
        })
        .collect();
    let given = route::allocate(&targets, &waiters, time::now_us());
    Ok(Plan { targets, tickets, waiters, given })
}

pub(crate) enum Waiting<'a> {
    Reserve { quiet: bool },
    Direct { quiet: bool, ask: bool },
    Shim(&'a mut crate::gate::Session, &'a dyn Fn(&str) -> Option<String>),
}

/// Wait for this run's turn. When it comes, the run is recorded as running on its
/// target, with what it may bill, before the queue lock is let go, so no other xt can
/// place a run on minutes this one has taken.
pub(crate) fn wait_turn(
    cfg: &Config,
    state: &State,
    mut ticket: Ticket,
    meta: &mut RunMeta,
    sig: &Signals,
    mut mode: Waiting<'_>,
    tree_for: impl Fn(&str) -> Option<String>,
) -> Result<Turn> {
    let quiet = !matches!(mode, Waiting::Reserve { quiet: false } | Waiting::Direct { quiet: false, .. });
    crate::identity::agent::sign_request(state, &ticket)?;
    {
        let _q = state.queue_lock()?;
        cfg.check_connections(&ticket.eligible)?;
        if cfg.defaults.supersede
            && let Some(old) = state
                .tickets()?
                .into_iter()
                .find(|t| t.key == ticket.key && t.demand.agent == ticket.demand.agent && t.pid != ticket.pid)
        {
            ticket.order_us = old.order_us;
            state.remove_ticket(&old);
            // Tells the older xt it was replaced, if it's still the one that owns that run.
            if let Ok(m) = state.read_meta(&old.id) {
                state.signal_owner(&m, libc::SIGUSR1);
            }
            if !quiet {
                eprintln!("xt: replaced the waiting run {} (same command here), keeping its place", old.id);
            }
        }
        state.write_ticket(&ticket)?;
    }
    let mut told = false;
    let mut line = crate::worker_queue::Line::default();
    let mut retry_cleanup = Instant::now();
    let mut available = BTreeMap::<String, Instant>::new();
    let mut wakes = crate::wake::Attempts::default();
    loop {
        if let Err(e) = crate::identity::agent::check_run(state, meta) {
            let _q = state.queue_lock()?;
            state.remove_ticket(&ticket);
            return Err(e);
        }
        if sig.stop().is_some() {
            let _q = state.queue_lock()?;
            state.remove_ticket(&ticket);
            return Ok(Turn::Cancelled);
        }
        if sig.replaced() {
            return Ok(Turn::Replaced);
        }
        // A lease owner may disappear after this request queued. Recovery
        // waits for the supervisor without blocking the global allocator.
        crate::lease::recover_waiting(cfg, state, &ticket)?;
        if let Waiting::Shim(gate, identity) = &mut mode {
            // The daemon wakes only candidates that can claim or must refuse.
            // Recheck under queue.lock in case the machine has since changed.
            use crate::gate::Admission;
            match gate.wait(&ticket.id, sig) {
                Ok(Admission::Ready) => (),
                Ok(Admission::Probe) => {
                    crate::placement::refresh(cfg, state, &ticket)?;
                    if !ticket.eligible.iter().any(|n| cfg.targets.get(n).is_some_and(|t| t.worker_queue)) {
                        continue;
                    }
                    // A worker ticket has to be advanced by its own client.
                    // Never claim on a probe wakeup without the gate's Ready.
                    let wanted = {
                        let console = crate::availability::Console::local(cfg);
                        let _q = state.queue_lock()?;
                        let pending =
                            plan(cfg, state, console)?.given.remove(&ticket.id).context("missing gate ticket")?;
                        if pending.target.is_some() {
                            continue;
                        }
                        pending.queue
                    };
                    line.update(state, cfg, &ticket, &wanted)?;
                    continue;
                }
                Ok(Admission::Join(_)) if gate.key != identity(&gate.salt) => {
                    // Inputs changed in the queue. Keep our ticket and
                    // decline the stream before reading any of its bytes.
                    **gate = crate::gate::connect(state, cfg)?;
                    continue;
                }
                other => {
                    let _q = state.queue_lock()?;
                    state.remove_ticket(&ticket);
                    return match other? {
                        Admission::Join(leader) => Ok(Turn::Joined(leader)),
                        _ => Ok(Turn::Cancelled),
                    };
                }
            }
        }
        if matches!(mode, Waiting::Reserve { .. } | Waiting::Direct { .. }) {
            crate::placement::refresh_waiting(cfg, state, &ticket, &wakes)?;
        }
        // The daemon can have a different PATH. Only the submitting
        // process can refresh the tool versions for its own local command.
        let refresh_local = ticket
            .demand
            .local_software
            .as_ref()
            .is_some_and(|inv| time::now_s().checked_sub(inv.sampled_at).is_none_or(|age| age > 30));
        if refresh_local {
            let requested = ticket.demand.local_software.as_ref().context("no local inventory")?.requested.clone();
            ticket.demand.local_software = Some(crate::software::discover(None, Some(requested), None)?);
            crate::software::managed::local(cfg, state, &mut ticket.demand, None);
        }
        let wanted;
        let mut check_pending = Vec::new();
        let console = crate::availability::Console::local(cfg);
        {
            let _q = state.queue_lock()?;
            if !state.has_ticket(&ticket) {
                return Ok(Turn::Replaced);
            }
            if refresh_local {
                if let Some(previous) = state.tickets()?.into_iter().find(|t| t.id == ticket.id) {
                    ticket.recovering = previous.recovering;
                }
                crate::identity::agent::sign_request(state, &ticket)?;
                state.write_ticket(&ticket)?;
            }
            let Plan { targets, tickets, waiters, mut given } = plan(cfg, state, console)?;
            let decision = given.get_mut(&ticket.id).context("missing queue decision")?;
            let wake = if matches!(mode, Waiting::Shim(..)) {
                None
            } else {
                let me = waiters.iter().find(|w| w.id == ticket.id).context("missing waiter")?;
                wakes.plan(cfg, &targets, me, decision)?
            };
            if let Some(name) = &decision.target {
                let t = cfg.target(name)?;
                let n = decision.slot.context("no slot assigned to selected target")?;
                let selected = if let Some(parent) = &decision.warm_parent {
                    crate::external::pool::take(state, &ticket, parent)?.map(|(lock, end)| (lock, Some(end)))
                } else {
                    state.try_slot(name, n)?.map(|lock| (lock, None))
                };
                if let Some((mut lock, warm_until)) = selected {
                    let view = targets.iter().find(|v| &v.name == name).context("missing target view")?;
                    let mut adjusted;
                    let view = if warm_until.is_some() {
                        adjusted = view.clone();
                        adjusted.policy.borrowed = Some(n);
                        &adjusted
                    } else {
                        view
                    };
                    let (charge, limits) = match state.authorize_claim(
                        meta,
                        cfg,
                        view,
                        tickets.iter().find(|entry| entry.id == ticket.id).context("missing ticket")?,
                    ) {
                        Ok(c) => c,
                        Err(e) => {
                            ticket.refused.push(format!("{name} {e}"));
                            if ticket.eligible.len() > 1 && matches!(mode, Waiting::Direct { .. }) {
                                ticket.eligible.retain(|v| v != name);
                                state.write_ticket(&ticket)?;
                                continue;
                            }
                            state.remove_ticket(&ticket);
                            let mut denied = route::Decision::default();
                            denied.reasons.insert(name.clone(), e.to_string());
                            crate::placement::record(state, &ticket, &targets, &denied, None)?;
                            return Ok(Turn::Refused(e.to_string()));
                        }
                    };
                    let over_budget = !limits.is_empty();
                    if over_budget
                        || (matches!(mode, Waiting::Direct { ask: true, .. }) && view.paid_for(ticket.timeout_secs))
                    {
                        let request = crate::identity::approval::Request {
                            run: meta.id.clone(),
                            agent: meta.demand.principal.clone(),
                            command_key: meta.demand.key.clone(),
                            target: name.clone(),
                            tree: tree_for(name),
                            minimum_minutes: (view.minimum_minutes > 0).then_some(view.minimum_minutes),
                            maximum_units: view.need(ticket.timeout_secs),
                            maximum_usd_micros: charge.as_ref().map(|c| c.reserved),
                            over_budget,
                            limits,
                            account: meta.account.clone(),
                        };
                        if !request.approved(state)? {
                            state.remove_ticket(&ticket);
                            drop(lock);
                            drop(_q);
                            line.update(state, cfg, &ticket, &BTreeMap::new())?;
                            let proposal = crate::placement::proposal(&ticket, &targets, decision);
                            match request.wait(state, meta, sig, proposal)? {
                                None => return Ok(Turn::Cancelled),
                                Some(false) => return Ok(Turn::Refused("spending request denied".into())),
                                Some(true) => {
                                    let _q = state.queue_lock()?;
                                    state.write_ticket(&ticket)?;
                                    continue;
                                }
                            }
                        }
                    }
                    // Only ask the provisional winner, after authorisation. A listing
                    // must never hold the allocator or the slot. Replan from scratch
                    // afterwards so holds, budgets and earlier waiters still win.
                    if matches!(mode, Waiting::Direct { .. })
                        && warm_until.is_none()
                        && ticket.eligible.len() > 1
                        && let Some(probe) = t.connector().offer_probe()
                        && available.get(name).is_none_or(|until| *until <= Instant::now())
                    {
                        drop(lock);
                        drop(_q);
                        let answer = probe(t, state, Instant::now() + Duration::from_secs(30));
                        if sig.stop().is_some() || sig.replaced() {
                            continue;
                        }
                        if matches!(answer, Ok(true)) {
                            // An acquisition always rechecks the inventory and
                            // destination just before recording its intent.
                            available.insert(name.clone(), Instant::now() + Duration::from_secs(10));
                            continue;
                        }
                        let _q = state.queue_lock()?;
                        if !state.has_ticket(&ticket) {
                            return Ok(Turn::Replaced);
                        }
                        if let Err(e) = answer {
                            state.remove_ticket(&ticket);
                            let mut denied = route::Decision::default();
                            denied.reasons.insert(name.clone(), "provider capacity unconfirmed".into());
                            crate::placement::record(state, &ticket, &targets, &denied, None)?;
                            return Err(e).with_context(|| format!("{name}: provider capacity unconfirmed"));
                        }
                        let reason = format!("{name} has no capacity on any offer");
                        if !quiet {
                            eprintln!("xt: {reason}, checking the remaining targets");
                        }
                        ticket.refused.push(reason);
                        ticket.eligible.retain(|other| other != name);
                        if let Some(previous) = state.tickets()?.into_iter().find(|t| t.id == ticket.id) {
                            ticket.recovering = previous.recovering;
                        }
                        state.write_ticket(&ticket)?;
                        continue;
                    }
                    if t.worker_queue {
                        lock.worker = Some(line.take(name, n)?);
                    }
                    crate::placement::record(state, &ticket, &targets, decision, Some(n))?;
                    if matches!(mode, Waiting::Reserve { .. }) {
                        state.remove_ticket(&ticket);
                        meta.claim = decision.claim.clone();
                        meta.toolchains.clone_from(&decision.toolchains);
                        return Ok(Turn::Got(name.clone(), n, lock));
                    }
                    if matches!(mode, Waiting::Shim(..)) && t.probes_worker() {
                        state.offer_claim(
                            meta,
                            Some((name, n, decision.claim.clone().context("no worker capacity claim")?)),
                        )?;
                        state.remove_ticket(&ticket);
                        return Ok(Turn::Offer(name.clone(), n, lock));
                    }
                    state.transition(meta, RunState::Running, |m| {
                        m.claim = decision.claim.clone();
                        m.toolchains.clone_from(&decision.toolchains);
                        m.wake_ms = decision.wakes.get(name).and_then(|r| r.ready_ms);
                        m.target = Some(name.clone());
                        m.demand.local_software = ticket.demand.local_software.clone();
                        m.execution = Some(crate::state::Execution::for_target(t));
                        m.slot = Some(n);
                        let now = time::now_us();
                        m.started = Some(now / 1_000_000);
                        m.started_us = Some(now);
                        m.limit_secs = limit_on(t, ticket.timeout_secs);
                        if let Some(until) = warm_until {
                            m.warm_parent = decision.warm_parent.clone();
                            m.expires_us = Some(until.saturating_mul(1_000_000));
                            m.limit_secs = m.limit_secs.map(|s| s.min(until.saturating_sub(time::now_s())));
                        } else if t.kind.metered() {
                            state.record_ci(&m.id, Event::Prepare)?;
                            let mut reservation = Reservation::new(name, t);
                            reservation.charge = charge;
                            m.ci = Some(reservation);
                        }
                        if t.uses_worker() {
                            crate::state::ssh::Execution::prepare(state, &m.id, t, kind::script_sum())?;
                        }
                        m.tree = tree_for(name);
                        Ok(())
                    })?;
                    state.remove_ticket(&ticket);
                    return Ok(Turn::Got(name.clone(), n, lock));
                }
            }
            crate::placement::record(state, &ticket, &targets, decision, None)?;
            if ticket.eligible.iter().all(|name| decision.impossible.contains(name)) {
                state.remove_ticket(&ticket);
                return Ok(Turn::Refused(
                    decision.reasons.iter().map(|(name, why)| format!("{name} {why}")).collect::<Vec<_>>().join(", "),
                ));
            }
            // Minutes spent while it waited (other runs ended and were billed).
            if let Some(me) = waiters.iter().find(|w| w.id == ticket.id)
                && let Some(why) = route::never_this_month(&targets, me)
            {
                state.remove_ticket(&ticket);
                return Ok(Turn::Refused(why));
            }
            wanted = decision.queue.clone();
            // Only the oldest waiter for a target checks its pending jobs.
            // Never contact a provider under the global queue lock.
            if Instant::now() >= retry_cleanup {
                retry_cleanup = Instant::now() + Duration::from_secs(15);
                for name in &ticket.eligible {
                    if cfg.target(name)?.kind.metered()
                        && !tickets.iter().take_while(|t| t.id != ticket.id).any(|t| t.eligible.contains(name))
                    {
                        check_pending.push(name.clone());
                    }
                }
            }
            if !told && !quiet {
                let mut note = waiting_note(state, &ticket, &tickets, &targets);
                for (name, why) in &decision.reasons {
                    if !matches!(why.as_str(), "held" | "no free slot" | "insufficient included minutes or budget") {
                        note.push_str(&format!("; {name} {why}"));
                    }
                }
                eprintln!("xt: {note}");
            }
            told = true;
            if let Some(name) = wake {
                drop(_q);
                if let Some(report) = wakes.send(cfg, state, &ticket, &name, quiet)? {
                    // Preserve the send result even if cancelled during the next probe.
                    decision.wakes.insert(name, report);
                    crate::placement::record(state, &ticket, &targets, decision, None)?;
                }
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
        }
        if line.update(state, cfg, &ticket, &wanted)? || matches!(mode, Waiting::Shim(..)) {
            continue;
        }
        if !check_pending.is_empty() && crate::reap::check_waiting(cfg, state, &check_pending, quiet)? {
            continue;
        }
        for _ in 0..10 {
            if !wanted.is_empty() && line.update(state, cfg, &ticket, &wanted)? {
                break;
            }
            if sig.stop().is_some() || sig.replaced() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn waiting_note(state: &State, me: &Ticket, tickets: &[Ticket], targets: &[TargetView]) -> String {
    let ahead = tickets
        .iter()
        .take_while(|t| t.id != me.id)
        .filter(|t| t.eligible.iter().any(|e| me.eligible.contains(e)))
        .count();
    let held: Vec<String> = me
        .eligible
        .iter()
        .filter_map(|n| {
            state
                .hold_reason(n)
                .map(|r| if r.is_empty() { format!("{n} is held") } else { format!("{n} is held ({r})") })
        })
        .collect();
    let mut note = format!("waiting for room on {} ({ahead} ahead)", me.eligible.join(", "));
    if !held.is_empty() {
        note.push_str(&format!("; {}", held.join(", ")));
    }
    let spent: Vec<&str> = targets
        .iter()
        .filter(|t| t.paid_for(me.timeout_secs) && me.eligible.contains(&t.name))
        .map(|t| t.name.as_str())
        .collect();
    if !spent.is_empty() {
        let when = match me.pay_after_us {
            _ if targets.iter().any(|t| t.policy.included_only && spent.contains(&t.name.as_str())) => {
                "provider policy requires included minutes".to_owned()
            }
            None => "it may not pay (--paid, or paid in the config)".to_string(),
            Some(t) => format!("it may pay in {}", duration::format(t.saturating_sub(time::now_us()) / 1_000_000)),
        };
        note.push_str(&format!(
            "; {} hasn't the included minutes left that this run may use (runs in flight hold back what they may bill), and {when}",
            spent.join(", ")
        ));
    }
    note
}

/// Keep original OS strings for the direct path. Never persist intercepted argv.
pub struct Intercepted {
    pub gate: crate::gate::Session,
    pub target: String,
    pub class: crate::classify::Class,
    pub cwd: std::path::PathBuf,
    pub id: String,
    pub argv: Vec<std::ffi::OsString>,
    pub path: std::ffi::OsString,
}

struct MoveRequest<'a> {
    cfg: &'a Config,
    state: &'a State,
    sig: &'a Signals,
    name: &'a str,
    slot: u32,
    argv: &'a [std::ffi::OsString],
    path: &'a std::ffi::OsStr,
    cwd: &'a std::path::Path,
    tool: &'a str,
}

impl MoveRequest<'_> {
    fn execute(&self, meta: &mut RunMeta, lock: &mut Lock) -> Result<i32> {
        use crate::state::ssh::{Execution, Phase};
        let Self { cfg, state, sig, name, slot, argv, path, cwd, tool } = *self;
        let target = cfg.target(name)?;
        let id = meta.id.clone();
        let workspace = meta.workspace.clone();
        reap_previous(cfg, state, name, slot, lock, true)?;
        // Charge preparation to the remote execution estimate. Future
        // placement needs the cost of delivery and setup as well as the tool.
        let claimed = time::now_us();
        let deadline = Some(Instant::now() + Duration::from_secs(60));
        let repo = snapshot::find_repo(cwd, deadline)?.context("no repository")?;
        anyhow::ensure!(repo.root.join(&repo.rel) == cwd, "repository directory changed");
        let mut opts = snapshot_options(target, state)?;
        opts.refuse_secrets = true;
        opts.intercepted = true;
        let snap = repo.snapshot(Source::WorkingTree { untracked: true }, &opts)?;
        anyhow::ensure!(!snap.dirty || target.tree != Some(config::TreePolicy::Committed), "committed work only");
        let mut words = vec![tool];
        for arg in &argv[1..] {
            words.push(arg.to_str().context("non UTF-8 argument")?);
        }
        let line = format!("exec {}", command::quote_all(&words));
        let env = command_env(
            target,
            None,
            &[
                ("XT_RUN", id.clone()),
                ("XT_TARGET", name.to_owned()),
                ("XT_SLOT", slot.to_string()),
                ("XT_WORKSPACE", workspace.clone()),
                ("XT_COMMIT", repo.head.clone().unwrap_or_default()),
                ("XT_DIRTY", if snap.dirty { "1" } else { "0" }.into()),
            ],
            slot,
            &kind::ssh::slot_dir(target, &workspace, slot),
            target.work_dir.as_deref().context("no work directory")?,
            &id,
        )?;
        let key = crate::affinity::snapshot(target, &repo, &snap.commit);
        let class = meta.demand.class.name();
        let job = Job {
            toolchains: &[],
            startup: crate::placement::startup::Clock::new(),
            results: Default::default(),
            lease: None,
            tty: false,
            session: false,
            id: &id,
            target_name: name,
            target,
            slot,
            workspace: &workspace,
            cache_key: key.as_deref(),
            repo: Some(&repo),
            no_source: false,
            snapshot: Some(&snap),
            cwd,
            rel: &repo.rel,
            line: &line,
            env: &env,
            fetch: cfg.intercept.fetch.get(class).map_or(&[], Vec::as_slice),
            keep: &[],
            input: None,
            out: cwd,
            deadline,
            timeout_secs: None,
            min_memory_gbs: None,
            state,
            log: Arc::new(Mutex::new(OpenOptions::new().write(true).open("/dev/null")?)),
            quiet: true,
        };
        let started = Instant::now();
        let result = kind::ssh::offer(&job, sig, tool, path, || {
            crate::identity::agent::check_run(state, meta)?;
            state.transition(meta, RunState::Running, |m| {
                Execution::prepare(state, &id, target, kind::script_sum())?;
                m.started = Some(claimed / 1_000_000);
                m.started_us = Some(claimed);
                m.execution = Some(crate::state::Execution::for_target(target));
                m.commit = repo.head.clone();
                m.tree = Some(snap.commit.clone());
                m.dirty = snap.dirty;
                if let Some(key) = &key {
                    m.demand.cache_keys.insert(name.to_owned(), key.clone());
                }
                Ok(())
            })?;
            lock.write_note(&format!("{} {} {}\n", std::process::id(), id, time::now_s()))?;
            // Install the log only once this worker has accepted the offer.
            // A declined offer can still be admitted locally under the same ID.
            if let Some(file) = shim_log(meta, state)
                && let Ok(mut log) = job.log.lock()
            {
                *log = file;
            }
            eprintln!("xt: running on {name} (here busy, {class} slot {slot}, run {id})");
            Ok(())
        });
        if meta.state == RunState::Queued {
            bail!("offer declined");
        }
        match Execution::load(state, &id, target)?.context("no execution record")?.phase {
            Phase::Prepared => Execution::transition(state, &id, target, Phase::Discharged)?,
            Phase::Intended | Phase::Unresolved => {
                Execution::transition(state, &id, target, Phase::Unresolved)?;
                eprintln!("xt: worker cleanup pending for {id}, slot reserved. Retry with `xt cancel {id}`.");
                return Ok(if sig.stop().is_some() { CANCELLED } else { CANNOT_RUN });
            }
            Phase::Discharged => (),
        }
        let (next, exit, code) = match result {
            Ok(Outcome::Exited(code)) => (RunState::Done, Some(code), code),
            Ok(Outcome::Cancelled) => (RunState::Cancelled, None, CANCELLED),
            Ok(Outcome::TimedOut) => (RunState::Timeout, None, TIMED_OUT),
            Err(e) => {
                eprintln!("xt: {e:#}");
                (RunState::Failed, None, CANNOT_RUN)
            }
        };
        let startup = job.startup.observation(job.target_name, job.target);
        let _ = state.set_slot_last(name, slot, &workspace, key.as_ref());
        state.ledger_add(&LedgerEntry {
            warm_pool: false,
            warm_parent: None,
            unpriced: false,
            account: meta.account.clone(),
            principal: meta.demand.principal.clone(),
            usd_micros: 0,
            run: id,
            target: name.to_owned(),
            provider: target.provider_name(name),
            seconds: started.elapsed().as_secs(),
            billed_minutes: 0.0,
            core_seconds: None,
            session_started: None,
            gb_seconds: None,
        })?;
        let code = finish_job(state, meta, next, exit, code, startup)?;
        lock.clear_note()?;
        Ok(code)
    }
}

fn capture_decision(cfg: &Config) -> crate::state::ShimCapture {
    use crate::state::ShimCapture;
    if !cfg.intercept.save_output {
        ShimCapture::Off
    } else if std::env::var_os("XT_NO_LOG").is_some() {
        ShimCapture::OptedOut
    } else if !crate::merge::streams() {
        ShimCapture::IncompatibleStreams
    } else {
        ShimCapture::Requested
    }
}

fn shim_log(meta: &RunMeta, state: &State) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let id = &meta.id;
    if meta.shim_capture != Some(crate::state::ShimCapture::Requested) {
        return None;
    }
    // Only a fresh file in the owner's run directory. No fallbacks to an
    // existing or linked destination if the optional log cannot be opened.
    if state.run_dir(id).is_symlink() {
        return None;
    }
    OpenOptions::new().create_new(true).write(true).mode(0o600).open(state.log_path(id)).ok()
}

pub fn intercepted(cfg: &Config, state: &State, sig: &Signals, job: Intercepted) -> Result<i32> {
    use std::path::Path;
    let Intercepted { target, class, cwd, id, argv, path, mut gate } = job;
    let root = cwd.ancestors().find(|p| snapshot::marker(p)).unwrap_or(&cwd);
    let workspace = sanitize(&root.file_name().unwrap_or_default().to_string_lossy());
    let tool = Path::new(&argv[0]).file_name().unwrap_or_default().to_string_lossy();
    let now = time::now_us();
    // Command lines may contain secrets. Keep the actual arguments in memory.
    let identity = argv.iter().map(|s| s.as_encoded_bytes()).collect::<Vec<_>>().join(&0);
    let key = ring::digest::digest(&ring::digest::SHA256, &identity);
    let mut demand = Demand::new(class, Resources::default(), &workspace, &format!("{key:?}"), &cwd.to_string_lossy());
    let principal = crate::identity::agent::current(state)?;
    if let Some(g) = &principal {
        anyhow::ensure!(g.allows(&target), "local target outside agent grant");
        g.stamp(&mut demand);
    }
    if let Some(cache) = crate::affinity::local(cfg.target(&target)?, root) {
        demand.cache_keys.insert(target.clone(), cache);
    }
    let mut meta = RunMeta {
        account: crate::state::budget::account(cfg, state, principal.as_ref().map(|g| g.issuer.as_str()))?,
        id: id.clone(),
        pid: std::process::id(),
        demand: demand.clone(),
        workspace: workspace.clone(),
        command: format!("{tool} ({})", class.name()),
        shim_capture: Some(capture_decision(cfg)),
        cwd: cwd.display().to_string(),
        dir: cwd.strip_prefix(root)?.display().to_string(),
        created: now / 1_000_000,
        created_us: Some(now),
        ..Default::default()
    };
    state.create_run(&meta)?;
    let mut eligible = vec![target.clone()];
    let mut refused = Vec::new();
    let candidates = crate::overflow::candidates(cfg, root, class, &argv);
    // Only movement is conditional. The local invocation stays eligible
    // even if a project pin cannot be read or no remote offer matches.
    if !candidates.is_empty() {
        demand.selectors = cfg.intercept.selectors(class);
        let selection = crate::software::Selection::new(&demand.selectors, &[tool.to_string()])?;
        let pins = selection.local(root);
        for name in candidates {
            let t = &cfg.targets[&name];
            if principal.as_ref().is_some_and(|g| !g.allows(&name) || t.env.keys().any(|k| !g.secret_allowed(k))) {
                continue;
            }
            let Ok(tools) = &pins else {
                refused.push(format!("{name} cannot verify project tools"));
                continue;
            };
            match cfg.intercept.match_target(class, t) {
                Ok(labels) => {
                    demand.require_tools(&name, tools.clone(), labels, false, None)?;
                    eligible.push(name);
                }
                Err(missing) => refused.push(format!("{name} lacks {missing}")),
            }
        }
    }
    let mut ticket = Ticket {
        id: id.clone(),
        pid: meta.pid,
        demand,
        order_us: now,
        eligible,
        workspace: workspace.clone(),
        pay_after_us: None,
        timeout_secs: None,
        key: format!("shim-{id}"),
        refused,
        recovering: Default::default(),
    };
    let identity =
        |salt: &str| crate::merge::identity(root, &cwd, &argv, &path, class, salt, cfg.intercept.save_output);
    gate.key = identity(&gate.salt);
    let (name, slot, mut lock) = loop {
        match wait_turn(cfg, state, ticket.clone(), &mut meta, sig, Waiting::Shim(&mut gate, &identity), |_| None) {
            Ok(Turn::Joined(leader)) => {
                let now = time::now_us();
                let result = (|| {
                    let report = serde_json::json!({
                        "run":id,"at":now/1_000_000,"class":class,"joined_to":leader,
                        "decision":{"target":target},"summary":format!("joined run {leader} on {target}")
                    });
                    crate::state::write_atomic(
                        &state.run_dir(&id).join("placement.json"),
                        &serde_json::to_vec_pretty(&report)?,
                    )?;
                    state.transition(&mut meta, RunState::Running, |m| {
                        m.started = Some(now / 1_000_000);
                        m.started_us = Some(now);
                        m.target = Some(target.clone());
                        m.joined_to = Some(leader.clone());
                        m.execution = Some(crate::state::Execution::for_target(cfg.target(&target)?));
                        Ok(())
                    })?;
                    eprintln!("xt: joined run {leader} on {target} (run {id})");
                    gate.follow(sig)
                })();
                return match result {
                    Ok(Some(code)) => finish(state, &mut meta, RunState::Done, Some(code), code),
                    Ok(None) => finish(state, &mut meta, RunState::Cancelled, None, CANCELLED),
                    Err(e) => {
                        finish(state, &mut meta, RunState::Failed, None, CANNOT_RUN)?;
                        Err(e)
                    }
                };
            }
            Ok(Turn::Got(name, slot, lock)) => break (name, slot, lock),
            Ok(Turn::Offer(name, slot, mut lock)) => {
                let request = MoveRequest {
                    cfg,
                    state,
                    sig,
                    name: &name,
                    slot,
                    argv: &argv,
                    path: &path,
                    cwd: &cwd,
                    tool: &tool,
                };
                crate::identity::agent::watch(state, principal.as_ref());
                let result = request.execute(&mut meta, &mut lock);
                crate::placement::invalidate(state, &name);
                if meta.state != RunState::Queued {
                    return result;
                }
                // The launch gate was never opened. Rejoin with the SAME
                // arrival time, this time permitting only the local machine.
                state.offer_claim(&mut meta, None)?;
                ticket.refused.push(format!("{name} declined before launch"));
                ticket.eligible.truncate(1);
            }
            Ok(Turn::Cancelled) => return finish(state, &mut meta, RunState::Cancelled, None, CANCELLED),
            Ok(Turn::Replaced) => return finish(state, &mut meta, RunState::Replaced, None, REPLACED),
            Ok(Turn::Refused(why)) => {
                finish(state, &mut meta, RunState::Refused, None, CANNOT_RUN)?;
                bail!("{why}");
            }
            Err(e) => {
                finish(state, &mut meta, RunState::Failed, None, CANNOT_RUN)?;
                return Err(e);
            }
        }
    };
    crate::identity::agent::watch(state, principal.as_ref());
    let start = Instant::now();
    let result = (|| {
        reap_previous(cfg, state, &name, slot, &lock, true)?;
        crate::state::local::intend(state, &id)?;
        lock.write_note(&format!("{} {} {}\n", std::process::id(), id, time::now_s()))?;
        eprintln!("xt: running on {name} ({} slot {slot}, run {id})", class.name());
        let jobs = parallelism(&meta, &argv);
        // A relief limit belongs to this execution. Compare the callers'
        // own environments first, including any explicit tool job counts.
        let publisher = if gate.key.is_some() && gate.key == identity(&gate.salt) { gate.publish(&id) } else { None };
        let publisher = crate::merge::Publisher::with_log(publisher, shim_log(&meta, state));
        let result = kind::local::run_shim(state, &id, &argv, &path, jobs, sig, publisher.as_ref());
        crate::state::local::reconcile(state, &id)?;
        if let (Some(p), Ok(code)) = (publisher, &result) {
            p.finish(code.unwrap_or(CANCELLED));
        }
        result
    })();
    let (word, exit, code) = match result {
        Ok(Some(code)) => (RunState::Done, Some(code), code),
        Ok(None) => (RunState::Cancelled, None, CANCELLED),
        Err(e) => {
            if !matches!(
                crate::state::local::load(&state.run_dir(&id)),
                Ok(crate::state::local::Process::Active { .. } | crate::state::local::Process::Unresolved { .. })
            ) {
                finish(state, &mut meta, RunState::Failed, None, CANNOT_RUN)?;
            }
            return Err(e);
        }
    };
    let _ = state.set_slot_last(&name, slot, &workspace, meta.demand.cache_keys.get(&name));
    state.ledger_add(&LedgerEntry {
        warm_pool: false,
        warm_parent: None,
        unpriced: false,
        account: meta.account.clone(),
        principal: meta.demand.principal.clone(),
        usd_micros: 0,
        run: id,
        target: name.clone(),
        provider: cfg.target(&name)?.provider_name(&name),
        seconds: start.elapsed().as_secs(),
        billed_minutes: 0.0,
        core_seconds: None,
        session_started: None,
        gb_seconds: None,
    })?;
    let code = finish(state, &mut meta, word, exit, code)?;
    lock.clear_note()?;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handback_keeps_worker_identity_and_isolation() -> Result<()> {
        let cfg = Config::parse(&format!(
            r#"
[targets.lent]
kind="ssh"
host="worker@box"
work_dir="/work"
runtime="vm"
worker_queue=true
image="sha256:{}"
egress=[]
[targets.here]
kind="local"
tags=["runtime:vm"]
"#,
            "a".repeat(64)
        ))?;
        let mut first = cfg.target("lent")?.clone();
        assert!(!retry_destination(&first, cfg.target("here")?));
        let mut next = first.clone();
        next.host = Some("different@BOX.".into());
        assert!(!retry_destination(&first, &next));
        next.host = Some("worker@other".into());
        assert!(retry_destination(&first, &next));
        for field in ["setup", "env", "pass", "image", "host"] {
            let mut changed = next.clone();
            match field {
                "setup" => changed.setup = Some("different".into()),
                "env" => {
                    changed.env.insert("KEY".into(), "different".into());
                }
                "pass" => changed.pass_env.push("EXTRA".into()),
                "image" => changed.image = Some(format!("sha256:{}", "b".repeat(64))),
                _ => changed.runtime = None,
            }
            assert!(!retry_destination(&first, &changed), "{field}");
        }
        first.worker_device = Some("device-a".into());
        assert!(!retry_destination(&first, &next));
        next.worker_device = first.worker_device.clone();
        assert!(!retry_destination(&first, &next));
        next.worker_device = Some("device-b".into());
        assert!(retry_destination(&first, &next));
        Ok(())
    }

    #[test]
    fn workspace_names_are_safe() {
        assert_eq!(sanitize("my repo"), "my-repo");
        assert_eq!(sanitize(".hidden"), "w.hidden");
        assert_eq!(sanitize("app_2.x"), "app_2.x");
    }
}
