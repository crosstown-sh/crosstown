//! Git branches carrying a single CI run's snapshot. xt/base/* is a shared
//! transfer cache and is never a candidate for cleanup.
use std::{
    collections::BTreeMap,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

use super::{Job, Outcome};
use crate::{
    config::Target,
    proc,
    state::{
        Lock, RunMeta, State,
        ci::{BranchPhase, Dispatch, Event},
    },
};

struct Remote<'a> {
    root: &'a Path,
    url: &'a str,
    token: &'a crate::credential::Bearer,
    deadline: Option<Instant>,
    interruptible: bool,
}

impl Remote<'_> {
    // A configured remote or URL rewrite could send the write to a different
    // repository from the one whose privacy and ref we checked. Read the
    // effective config (including includes and command-line overrides) before
    // each operation. Never echo this output: other URLs may contain secrets.
    fn check_url(&self) -> Result<()> {
        let mut config = Command::new("git");
        config.arg("-C").arg(self.root).args([
            "config",
            "--null",
            "--get-regexp",
            r"^(url\..*\.(push)?insteadof|remote\..*\.(url|pushurl))$",
        ]);
        let out = proc::output(&mut config, None, self.deadline, self.interruptible)?;
        ensure!(matches!(out.status.code(), Some(0 | 1)), "can't check Git destination settings");
        for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let split = entry.iter().position(|b| *b == b'\n').context("invalid Git destination setting")?;
            let (key, value) = (&entry[..split], &entry[split + 1..]);
            if key.starts_with(b"url.") {
                ensure!(
                    !self.url.as_bytes().starts_with(value),
                    "Git would rewrite push_url; configure the final destination explicitly"
                );
            } else {
                let name = key
                    .strip_prefix(b"remote.")
                    .and_then(|k| k.strip_suffix(b".url").or_else(|| k.strip_suffix(b".pushurl")));
                ensure!(name != Some(self.url.as_bytes()), "push_url names a configured Git remote; use its exact URL");
            }
        }
        Ok(())
    }

    fn git(&self) -> Result<Command> {
        let dest = super::provider::destination(self.url)?;
        self.check_url()?;
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(self.root).args(["-c", "http.followRedirects=false"]).env("GIT_TERMINAL_PROMPT", "0");
        if matches!(dest, super::provider::Destination::Github(_)) && self.url.starts_with("https://") {
            // Always use this account, including when Git has cached a
            // different username or an HTTP header for github.com.
            cmd.args([
                "-c",
                "credential.helper=",
                "-c",
                "credential.username=x-access-token",
                "-c",
                "http.extraHeader=",
            ])
            .env("LC_ALL", "C")
            .env("GIT_ASKPASS", std::env::current_exe()?)
            .env("XT_GIT_TOKEN", self.token.get(self.deadline, self.interruptible)?.as_str())
            .env("XT_ASKPASS", "XT_GIT_TOKEN");
        }
        Ok(cmd)
    }

    fn refs(&self, pattern: &str) -> Result<BTreeMap<String, String>> {
        let mut git = self.git()?;
        git.args(["ls-remote", "--refs", "--", self.url, pattern]);
        let out = proc::output(&mut git, None, self.deadline, self.interruptible)?;
        ensure!(out.status.success(), "can't verify the runs repository's refs");
        let mut refs = BTreeMap::new();
        for line in std::str::from_utf8(&out.stdout)?.lines() {
            let (tip, name) = line.split_once('\t').context("invalid git ref listing")?;
            ensure!(valid_oid(tip), "invalid git object id");
            ensure!(refs.insert(name.into(), tip.into()).is_none(), "ambiguous git ref {name}");
        }
        Ok(refs)
    }

    fn push(&self, spec: &str, lease: Option<(&str, &str)>, guard: Option<Lock>) -> Result<()> {
        let mut git = self.git()?;
        git.args(["push", "--quiet", "--no-verify", "--atomic", "--no-follow-tags", "--recurse-submodules=no"]);
        if let Some((name, expected)) = lease {
            git.arg(format!("--force-with-lease={name}:{expected}"));
        }
        git.args(["--", self.url, spec]);
        if let Some(lock) = guard {
            lock.inherit(&mut git);
        }
        let out = proc::output(&mut git, None, self.deadline, self.interruptible)?;
        if self.token.rotates() {
            ensure!(
                out.status.success(),
                "couldn't push project snapshot ref. Check installation access and branch rules"
            );
        }
        ensure!(out.status.success(), "couldn't push snapshot ref: {}", String::from_utf8_lossy(&out.stderr).trim());
        Ok(())
    }

    fn create(&self, name: &str, commit: &str, job: &Job) -> Result<()> {
        for delay in [2, 5, 0] {
            let guard = job.state.lock(&format!("runs/{}/push.lock", job.id))?;
            match self.push(&format!("{commit}:{name}"), Some((name, "")), Some(guard)) {
                Ok(()) => return Ok(()),
                Err(e) if proc::halt_of(&e).is_some() => return Err(e),
                Err(e) => {
                    // A push may have landed even when its reply was lost.
                    match self.refs(name)?.get(name) {
                        Some(tip) if tip == commit => return Ok(()),
                        Some(_) => bail!("{name} changed during creation"),
                        None if delay == 0 => return Err(e),
                        None => {
                            let wait = Duration::from_secs(delay);
                            if self.deadline.is_some_and(|d| Instant::now() + wait >= d) {
                                return Err(e);
                            }
                            proc::sleep(wait, self.deadline)?;
                        }
                    }
                }
            }
        }
        unreachable!()
    }

    fn remove(&self, name: &str, commit: &str) -> Result<()> {
        ensure!(valid_oid(commit), "invalid recorded snapshot");
        match self.refs(name)?.get(name) {
            None => return Ok(()),
            Some(tip) if tip != commit => bail!("{name} points to a different commit, leaving it alone"),
            _ => {}
        }
        // The server checks the tip again atomically, including a change
        // between ls-remote and push. An absent ref also settles a lost reply.
        let result = self.push(&format!(":{name}"), Some((name, commit)), None);
        if self.refs(name)?.contains_key(name) {
            result?;
            bail!("{name} still exists after deletion");
        }
        Ok(())
    }
}

fn valid_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn branch_ref(id: &str) -> Result<String> {
    ensure!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'), "invalid scratch branch id");
    Ok(format!("refs/heads/xt/{id}"))
}

pub fn with_snapshot(
    job: &Job,
    url: &str,
    token: &crate::credential::Bearer,
    dispatch: impl FnOnce(&str) -> Result<Outcome>,
) -> Result<Outcome> {
    let root = job.repo.context("CI needs a repository")?.object_root();
    let commit = &job.snapshot.context("CI needs a snapshot")?.commit;
    let name = branch_ref(job.id)?;
    let mut remote = Remote { root, url, token, deadline: job.deadline, interruptible: true };
    ensure!(remote.refs(&name)?.is_empty(), "{name} already exists, leaving it alone");
    job.state.record_ci(job.id, Event::IntendBranch(root))?;
    let result = (|| {
        remote.create(&name, commit, job)?;
        job.state.record_ci(job.id, Event::Branch(BranchPhase::Active))?;
        // The base ref only reduces the next upload. Concurrent changes are harmless.
        let soon = Instant::now() + Duration::from_secs(30);
        remote.deadline = Some(job.deadline.map_or(soon, |d| d.min(soon)));
        if job.target.github_app.is_none() {
            let _ = remote.push(&format!("+{commit}:refs/heads/xt/base/{}", job.workspace), None, None);
        }
        proc::check(job.deadline)?;
        dispatch(&format!("xt/{}", job.id))
    })();

    let record = job.state.dispatch(job.id)?.context("missing CI dispatch record")?;
    if record.seconds().is_some() {
        remote.interruptible = false;
        remote.deadline = Some(Instant::now() + Duration::from_secs(60));
        if let Err(e) = clean(job.state, job.id, &remote, commit) {
            eprintln!("xt: scratch branch cleanup pending: {e:#}");
        }
    } else {
        // The runner may still need to check out its branch.
        job.state.record_ci(job.id, Event::Branch(BranchPhase::Unresolved))?;
    }
    result
}

fn clean(state: &State, id: &str, remote: &Remote<'_>, commit: &str) -> Result<()> {
    // A dead owner may have left git behind mid-push. Observing absence
    // while the push is still running does not prove cleanup.
    let _lock = state.try_lock(&format!("runs/{id}/push.lock"))?.context("snapshot push still in progress")?;
    let result = remote.remove(&branch_ref(id)?, commit);
    if result.is_ok() {
        state.record_ci(id, Event::Branch(BranchPhase::Discharged))?;
    } else if let Some(record) = state.dispatch(id)?
        && record.open_branch().is_some_and(|b| b.phase != BranchPhase::Unresolved)
    {
        state.record_ci(id, Event::Branch(BranchPhase::Unresolved))?;
    }
    result
}

fn push_url(target: &Target) -> Result<String> {
    target
        .push_url
        .clone()
        .or_else(|| target.repo.as_ref().map(|r| format!("https://github.com/{r}.git")))
        .context("no runs repository")
}

/// Called only after checking the original destination and confirming that
/// the provider job has finished or that submission never began.
pub fn recover(state: &State, m: &RunMeta, t: &Target, record: &Dispatch) -> Result<()> {
    let Some(branch) = record.open_branch() else { return Ok(()) };
    let commit = m.tree.as_deref().context("missing scratch branch commit")?;
    let url = push_url(t)?;
    let token = super::github_app::git_credential(t, None)?;
    let remote = Remote {
        root: &branch.root,
        url: &url,
        token: &token,
        deadline: Some(Instant::now() + Duration::from_secs(60)),
        interruptible: true,
    };
    clean(state, &m.id, &remote, commit)
}

pub(crate) fn sweep(cx: &crate::connector::Cx) -> Result<i32> {
    let (target, t, state) = (cx.name, cx.target, cx.state);
    let mut pending = false;
    for (id, tip) in inventory(t)? {
        // A listed name alone never authorizes acting on a ref. A shared
        // repository may also contain branches from other customers.
        let live = id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && state.read_meta(&id).is_ok_and(|m| {
                m.is_live()
                    && m.tree.as_ref() == Some(&tip)
                    && state.owner_alive(&id)
                    && m.ci.as_ref().is_some_and(|ci| ci.verify(target, t).is_ok())
            });
        if live {
            println!("xt/{id}: active");
        } else {
            pending = true;
            println!("xt/{id}: ownership or completion unconfirmed, left untouched");
        }
    }
    Ok(i32::from(pending))
}

/// Inventory only. Deletions always go through recover(), with the original
/// run record, after the provider has confirmed the job's outcome.
pub fn inventory(t: &Target) -> Result<BTreeMap<String, String>> {
    let url = push_url(t)?;
    let token = super::github_app::git_credential(t, None)?;
    let remote = Remote {
        root: Path::new("."),
        url: &url,
        token: &token,
        deadline: Some(Instant::now() + Duration::from_secs(60)),
        interruptible: true,
    };
    let refs = remote.refs("refs/heads/xt/*")?;
    Ok(refs
        .into_iter()
        .filter_map(|(name, tip)| {
            let short = name.strip_prefix("refs/heads/xt/")?;
            (!short.starts_with("base/")).then(|| (short.into(), tip))
        })
        .collect())
}
