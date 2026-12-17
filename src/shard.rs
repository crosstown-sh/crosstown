//! A group holds no slot. Each numbered command goes through normal
//! admission and accounting, sharing a snapshot per transport policy.
use crate::{
    cli::RunArgs,
    command,
    config::Config,
    identity::agent,
    results, run,
    signals::Signals,
    snapshot::{self, Snapshot},
    state::{RunMeta, RunState, State},
    time,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    sync::{Arc, Mutex},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Shard {
    pub group: String,
    /// The group is 0, its children 1..=total.
    pub index: u32,
    pub total: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Outcome {
    pub index: u32,
    pub run: Option<String>,
    pub exit: i32,
}

#[derive(Clone)]
pub struct Part {
    pub shard: Shard,
    pub(crate) source: Option<Arc<snapshot::Repo>>,
    pub(crate) revision: Option<String>,
    snapshots: Arc<Mutex<BTreeMap<String, Snapshot>>>,
}
impl Part {
    pub fn snapshot(&self, key: &str, make: impl FnOnce() -> Result<Snapshot>) -> Result<Snapshot> {
        let mut snapshots = self.snapshots.lock().map_err(|_| anyhow::anyhow!("snapshot interrupted"))?;
        if let Some(s) = snapshots.get(key) {
            return Ok(s.clone());
        }
        let s = make()?;
        snapshots.insert(key.to_string(), s.clone());
        Ok(s)
    }

    fn expand(self, args: &RunArgs) -> Result<RunArgs> {
        let mut a = args.clone();
        let index = self.shard.index;
        let expand =
            |s: &str| s.replace("{shard}", &index.to_string()).replace("{shards}", &self.shard.total.to_string());
        for arg in a.command.iter_mut().chain(&mut a.keep).chain(&mut a.fetch) {
            *arg = expand(arg);
        }
        a.results.expand(expand);
        a.results.spec(None)?;
        if let Some(out) = &mut a.out {
            out.push(format!("part-{index}"));
        }
        a.shard = None;
        a.part = Some(self);
        Ok(a)
    }
}

pub fn run(cfg: &Config, state: &State, args: RunArgs, sig: &Signals, total: u32) -> Result<i32> {
    for token in ["{shard}", "{shards}"] {
        ensure!(args.command.iter().any(|s| s.contains(token)), "--shard needs {token} in the command");
    }
    let grant = agent::current(state)?;
    let cwd = std::env::current_dir()?;
    let deadline = args
        .timeout
        .as_deref()
        .map(crate::duration::parse)
        .transpose()?
        .map(|s| {
            std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(s))
                .ok_or_else(|| anyhow::anyhow!("timeout too large"))
        })
        .transpose()?;
    let repo = if args.no_source { None } else { snapshot::Repo::for_run(&cwd, &args.files, deadline)? };
    // Freeze source identity once. A concurrent jj refresh or branch move
    // must not give siblings different inputs, even across target policies.
    let revision = match (&repo, &args.rev) {
        (Some(repo), Some(rev)) => Some(repo.selector(rev)?),
        _ => None,
    };
    let repo = repo.map(Arc::new);
    let workspace = args
        .workspace
        .clone()
        .or_else(|| args.no_source.then(|| "machine".into()))
        .or_else(|| repo.as_ref().map(|r| r.name()))
        .unwrap_or_else(|| cwd.file_name().unwrap_or_default().to_string_lossy().into_owned());
    let (id, _owner) = state.reserve_run()?;
    let snapshots = Arc::new(Mutex::new(BTreeMap::new()));
    let shard = Shard { group: id.clone(), index: 0, total };
    let parts = (1..=total)
        .map(|index| {
            Part {
                shard: Shard { index, ..shard.clone() },
                snapshots: snapshots.clone(),
                source: repo.clone(),
                revision: revision.clone(),
            }
            .expand(&args)
        })
        .collect::<Result<Vec<_>>>()?;
    let now = time::now_us();
    let mut meta = RunMeta {
        account: crate::state::budget::account(cfg, state, grant.as_ref().map(|g| g.issuer.as_str()))?,
        id: id.clone(),
        shard: Some(shard),
        pid: std::process::id(),
        state: RunState::Queued,
        workspace: run::sanitize(&workspace),
        files: repo.as_ref().and_then(|r| r.file_summary()),
        tree: repo.as_ref().and_then(|r| r.file_snapshot()).map(|s| s.commit),
        no_source: args.no_source,
        dirty: !args.files.is_empty(),
        cwd: cwd.display().to_string(),
        dir: repo.as_ref().map(|r| r.rel.clone()).unwrap_or_default(),
        command: command::shell_line(&args.command),
        created: now / 1_000_000,
        created_us: Some(now),
        ..Default::default()
    };
    if let Some(g) = &grant {
        g.stamp(&mut meta.demand);
    }
    agent::watch(state, grant.as_ref());
    let mut log = fs::File::create(state.log_path(&id))?;
    crate::state::request::link(&id)?;
    state.create_run(&meta)?;
    state.transition(&mut meta, RunState::Running, |m| {
        m.started = Some(m.created);
        m.started_us = m.created_us;
        Ok(())
    })?;
    if !args.quiet {
        eprintln!("xt: group {id}, {total} shards");
    }
    let codes = std::thread::scope(|scope| {
        let workers = parts
            .into_iter()
            .map(|a| std::thread::Builder::new().spawn_scoped(scope, move || run::execute(cfg, state, a, sig, None)))
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .enumerate()
            .map(|(i, worker)| {
                let status = worker
                    .map_err(anyhow::Error::from)
                    .and_then(|w| w.join().unwrap_or_else(|_| Err(anyhow::anyhow!("worker stopped"))));
                status.unwrap_or_else(|e| {
                    eprintln!("xt: shard {}: {e:#}", i + 1);
                    run::CANNOT_RUN
                })
            })
            .collect::<Vec<_>>()
    });
    let mut exit = codes.iter().copied().max().unwrap_or(run::CANNOT_RUN);
    let merged = (|| -> Result<()> {
        let mut children = BTreeMap::new();
        for m in state.runs()? {
            if let Some(s) = m.shard
                && s.group == id
                && s.index > 0
            {
                ensure!(m.demand.principal == meta.demand.principal, "shard principal changed");
                children.insert(s.index, m.id);
            }
        }
        let mut outcomes = Vec::new();
        for (index, code) in (1..=total).zip(codes) {
            let child = children.remove(&index);
            let line = format!("shard {index}/{total}  {}  exit {code}", child.as_deref().unwrap_or("unplaced"));
            writeln!(log, "{line}")?;
            if !args.quiet {
                eprintln!("xt: {line}");
            }
            outcomes.push(Outcome { index, run: child, exit: code });
        }
        results::merge(state, &id, exit, outcomes, args.quiet)
    })();
    let next = if let Err(e) = merged {
        eprintln!("xt: could not merge group {id}: {e:#}");
        if exit == 0 {
            exit = run::CANNOT_RUN;
        }
        RunState::Failed
    } else if sig.stop().is_some() {
        RunState::Cancelled
    } else {
        RunState::Done
    };
    state.transition(&mut meta, next, |m| {
        m.exit = Some(exit);
        Ok(())
    })?;
    Ok(exit)
}
