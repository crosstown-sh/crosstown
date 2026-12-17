//! Serial watch runs. Sample before execution so changes during a slow
//! command are seen on the next pass. Never interrupt a running suite.
use super::{Exec, Lease, Phase, Request, acquire, execute_as, release};
use crate::{config::Config, identity::agent, proc, run, signals::Signals, snapshot, state::State};
use anyhow::{Context, Result, ensure};
use clap::Args;
use std::{
    ffi::OsStr,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    thread::sleep,
    time::{Duration, Instant},
};

#[derive(Args)]
pub struct Watch {
    #[command(flatten)]
    results: crate::results::Options,
    #[command(flatten)]
    request: Request,
    /// Limit each invocation separately
    #[arg(long)]
    timeout: Option<String>,
    #[arg(long)]
    env: Vec<String>,
    /// Supply a named keychain secret to this command
    #[arg(long = "secret", value_name = "NAME")]
    secrets: Vec<String>,
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

// Porcelain v2 includes staged changes and the HEAD object. A second
// edit to a dirty file need not change the status, so include its stat.
// NUL framing keeps filenames byte-exact even across embedded newlines.
fn fingerprint(repo: &snapshot::Repo, overlay: &[PathBuf]) -> Result<u64> {
    fingerprint_at(repo, overlay, 0)
}

fn fingerprint_at(repo: &snapshot::Repo, overlay: &[PathBuf], depth: usize) -> Result<u64> {
    let root = &repo.root;
    let mut hash = DefaultHasher::new();
    let status = if repo.is_jj() {
        repo.watch_commit()?.hash(&mut hash);
        Vec::new()
    } else {
        let out = proc::output(
            Command::new("git").arg("-C").arg(root).args([
                "--no-optional-locks",
                "status",
                "--porcelain=v2",
                "--branch",
                "-z",
                "--no-renames",
                "--ignore-submodules=dirty",
                "--untracked-files=all",
            ]),
            None,
            None,
            true,
        )?;
        ensure!(out.status.success(), "cannot watch Git working tree: {}", String::from_utf8_lossy(&out.stderr).trim());
        hash.write(&out.stdout);
        out.stdout
    };
    let observe = |path: &Path, hash: &mut DefaultHasher| -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(m) => (m.ino(), m.mode(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()).hash(hash),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0u64.hash(hash),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    };
    for line in status.split(|&b| b == 0) {
        let fields = match line.first() {
            Some(b'?') => 1,
            Some(b'1') => 8,
            Some(b'u') => 10,
            Some(b'#') | None => continue,
            _ => anyhow::bail!("unexpected Git status record"),
        };
        let name = line.splitn(fields + 1, |&b| b == b' ').nth(fields).context("invalid Git status record")?;
        let path = root.join(OsStr::from_bytes(name));
        observe(&path, &mut hash)?;
    }
    // A superproject has only a dirty bit for the nested checkout.
    // Include child stats so repeated edits change the fingerprint.
    for path in repo.module_paths()? {
        path.hash(&mut hash);
        if root.join(&path).join(".git").exists() {
            let child = repo.submodule(&path, depth)?;
            fingerprint_at(&child, &[], depth + 1)?.hash(&mut hash);
        }
    }
    for path in overlay {
        observe(path, &mut hash)?;
    }
    Ok(hash.finish())
}

pub fn watch(cfg: &Config, state: &State, args: Watch, sig: &Signals) -> Result<i32> {
    ensure!(!args.request.no_source, "watch requires source and cannot use --no-source");
    let grant = agent::current(state)?;
    if !args.secrets.is_empty() {
        let t = cfg.target(&args.request.target).context("--secret on watch needs an explicit target")?;
        crate::secrets::policy(t, &args.secrets, grant.as_ref(), false)?;
    }
    let repo = snapshot::find_repo(&std::env::current_dir()?, None)?
        .context("xt watch requires a Git or Jujutsu working tree")?;
    let mut holder = None;
    let Some(l) =
        acquire(cfg, state, args.request, sig, super::Acquisition::Foreground(super::HolderMode::Watch, &mut holder))?
    else {
        return Ok(run::CANCELLED);
    };
    agent::watch(state, grant.as_ref());
    let monitor = || -> Result<i32> {
        let overlay = if l.ssh.is_some() {
            run::snapshot_options(cfg.target(&l.target)?, state)?.overlay.into_values().collect::<Vec<_>>()
        } else {
            vec![]
        };
        eprintln!("xt: watching {} on {} slot {} ({})", repo.root.display(), l.target, l.slot, l.id);
        let mut last = None;
        let mut exit = 0;
        loop {
            if sig.stop().is_some() {
                return Ok(run::CANCELLED);
            }
            match Lease::read(state, &l.id)?.state {
                Phase::Ready => (),
                Phase::Expired | Phase::Released | Phase::Releasing => return Ok(exit),
                _ => anyhow::bail!("watch lease {} no longer ready", l.id),
            }
            let next = fingerprint(&repo, &overlay)?;
            if last != Some(next) {
                if last.is_some() {
                    sleep(Duration::from_millis(200));
                    if fingerprint(&repo, &overlay)? != next {
                        continue;
                    }
                }
                last = Some(next);
                exit = execute_as(
                    cfg,
                    state,
                    Exec {
                        results: args.results.clone(),
                        lease: l.id.clone(),
                        sync: l.ssh.is_some(),
                        command: args.command.clone(),
                        timeout: args.timeout.clone(),
                        env: args.env.clone(),
                        secrets: args.secrets.clone(),
                        ..Default::default()
                    },
                    sig,
                    super::Invocation::Watch,
                )?;
                eprintln!("xt: exit {exit}, watching for changes");
            }
            let until = Instant::now() + Duration::from_secs(1);
            while Instant::now() < until && sig.stop().is_none() {
                sleep(Duration::from_millis(80));
            }
        }
    };
    let result = monitor();
    release(cfg, state, &l.id)?;
    if sig.stop().is_some() {
        return Ok(run::CANCELLED);
    }
    result
}
