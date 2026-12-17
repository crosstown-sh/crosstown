//! GitHub Actions: one generic workflow in a runs repository, dispatched with
//! the run's spec. The snapshot goes to a scratch branch there.

use std::{
    io::{Cursor, Read, Write},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{
    Job, Outcome,
    provider::{
        Interrupt, base64_decode, cache_spec, ensure_private, inline_step, job_seconds, note, pause, poll_every,
        toml_to_json, write_fetched,
    },
};
use crate::{
    config::Target,
    http::Api,
    signals::Signals,
    snapshot::Snapshot,
    state::ci::{Dispatch, Event},
};

const WORKFLOW: &str = include_str!("github-workflow.yml");
const STEP: &str = include_str!("github-step.sh");

/// The workflow file a runs repository needs, with the run step inlined.
pub fn workflow() -> String {
    inline_step(WORKFLOW, STEP, 10)
}

pub struct Gh {
    pub api: Api,
    api_base: String,
    repo: String,
    workflow: String,
    branch: String,
    push_url: String,
    token: crate::credential::Bearer,
    app: bool,
}

impl Gh {
    pub fn new(t: &Target) -> Result<Gh> {
        Self::before(t, None)
    }

    fn before(t: &Target, deadline: Option<Instant>) -> Result<Gh> {
        let token = super::github_app::git_credential(t, deadline)?;
        let repo = t.repo.clone().context("a github target needs a repo")?;
        let api_base = t.api_url.clone().unwrap_or_else(|| "https://api.github.com".into());
        let mut api = Api::github_bearer(&api_base, token.clone());
        api.trust_hosts(&t.credential_hosts);
        Ok(Gh {
            api,
            api_base,
            app: t.github_app.is_some(),
            push_url: t.push_url.clone().unwrap_or_else(|| format!("https://github.com/{repo}.git")),
            workflow: t.workflow.clone().unwrap_or_else(|| "xt.yml".into()),
            branch: t.branch.clone().unwrap_or_else(|| "main".into()),
            repo,
            token,
        })
    }

    fn look_for_run(&self, id: &str, window: Duration) -> Result<Option<u64>> {
        let title = format!("xt {id}");
        let end = Instant::now() + window;
        loop {
            let runs = self.api.get(&format!(
                "/repos/{}/actions/workflows/{}/runs?event=workflow_dispatch&per_page=50",
                self.repo, self.workflow
            ))?;
            let mut matches =
                runs["workflow_runs"].as_array().into_iter().flatten().filter(|r| r["display_title"] == title.as_str());
            let found = matches.next().and_then(|r| r["id"].as_u64());
            if matches.next().is_some() {
                bail!("multiple GitHub runs named {title}");
            }
            if found.is_some() || Instant::now() >= end {
                return Ok(found);
            }
            self.api.pause(Duration::from_secs(2).min(end.saturating_duration_since(Instant::now())))?;
        }
    }

    fn confirmed_seconds(&self, run_id: u64) -> Result<u64> {
        let jobs = self.api.get(&format!("/repos/{}/actions/runs/{run_id}/jobs", self.repo))?;
        let list = jobs["jobs"].as_array().context("GitHub hasn't reported jobs")?;
        match list.as_slice() {
            [] if jobs["total_count"] == 0 => Ok(0),
            [job] if job["status"] == "completed" => duration(job).context("GitHub hasn't confirmed job duration"),
            _ => bail!("GitHub hasn't confirmed the end of the job"),
        }
    }

    /// A successful cancel is only an acknowledgement. Require a completed run
    /// and the final job timings before returning its charge.
    fn stop_and_count(&self, run_id: u64) -> Result<u64> {
        self.api.for_cleanup();
        self.cancel(run_id)?;
        for _ in 0..30 {
            let run = self.api.get(&format!("/repos/{}/actions/runs/{run_id}", self.repo))?;
            if run["status"] == "completed" {
                return self.confirmed_seconds(run_id);
            }
            self.api.pause(Duration::from_secs(2))?;
        }
        bail!("GitHub hasn't confirmed that run {run_id} ended")
    }

    pub fn recover(&self, id: &str, dispatch: &Dispatch, cancel: bool) -> Result<u64> {
        let run_id = match dispatch.github_run {
            Some(n) => n,
            None if dispatch.github_dispatched => {
                self.look_for_run(id, Duration::ZERO)?.context("GitHub hasn't identified the dispatched run yet")?
            }
            None => bail!("no GitHub dispatch identity for {id}"),
        };
        let run = self.api.get(&format!("/repos/{}/actions/runs/{run_id}", self.repo))?;
        if run["display_title"] != format!("xt {id}") || run["id"] != run_id {
            bail!("GitHub run {run_id} doesn't match xt run {id}");
        }
        if run["status"] == "completed" {
            self.confirmed_seconds(run_id)
        } else if cancel {
            self.stop_and_count(run_id)
        } else {
            bail!("GitHub run {run_id} hasn't finished")
        }
    }

    pub fn cancel(&self, run_id: u64) -> Result<()> {
        match self.api.post(&format!("/repos/{}/actions/runs/{run_id}/cancel", self.repo), None) {
            Ok(_) => Ok(()),
            // 409: it had already ended.
            Err(e) if e.to_string().contains(" 409 ") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Is the runs repository there, private, and does it have the workflow?
    pub fn check(&self) -> Result<String> {
        use crate::connector::CheckIssue as Issue;
        let repo = self.api.get(&format!("/repos/{}", self.repo)).context(Issue::RepositoryUnavailable)?;
        if self.app && !repo["full_name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&self.repo)) {
            bail!(Issue::ProjectMismatch);
        }
        match repo["private"].as_bool() {
            Some(true) => (),
            Some(false) => bail!(Issue::RepositoryPublic),
            None => bail!(Issue::RepositoryUnavailable),
        }
        let info = self
            .api
            .get(&format!("/repos/{}/actions/workflows/{}", self.repo, self.workflow))
            .context(Issue::WorkflowUnavailable)?;
        if info["state"] != "active" {
            if !info["state"].is_string() {
                bail!(Issue::WorkflowUnavailable);
            }
            bail!(Issue::WorkflowInactive);
        }
        if info["path"] != format!(".github/workflows/{}", self.workflow) {
            bail!(Issue::WorkflowPathMismatch);
        }
        let file = self
            .api
            .get(&format!("/repos/{}/contents/.github/workflows/{}?ref={}", self.repo, self.workflow, self.branch))
            .context(Issue::WorkflowUnreadable)?;
        let text = file["content"].as_str().and_then(base64_decode).context(Issue::WorkflowUnreadable)?;
        if text != workflow().as_bytes() {
            bail!(Issue::WorkflowChanged);
        }
        Ok(format!("{} is private and its {} is current", self.repo, self.workflow))
    }

    pub fn check_billing(t: &Target, account: &str, routing: bool) -> Result<()> {
        let (kind, owner) = account.split_once(':').context("expected user:NAME or org:NAME")?;
        anyhow::ensure!(
            matches!(kind, "org" | "user") && crate::config::valid_name(owner) && !matches!(owner, "." | ".."),
            "expected user:NAME or org:NAME"
        );
        if routing {
            anyhow::ensure!(
                t.repo
                    .as_deref()
                    .and_then(|r| r.split_once('/'))
                    .is_some_and(|(org, _)| org.eq_ignore_ascii_case(owner)),
                "billing account must own every runs repository in its pool"
            );
        }
        Ok(())
    }

    pub fn actions_usage(t: &Target, billing: &str, pool: &crate::billing::Pool) -> Result<crate::billing::Bill> {
        let deadline = Instant::now() + Duration::from_secs(6);
        let gh = Self::before(t, Some(deadline))?;
        gh.api.set_deadline(Some(deadline));
        let (kind, name) = billing.split_once(':').context("billing is user:NAME or org:NAME")?;
        let base = if kind == "org" { "organizations" } else { "users" };
        let (y, m) = pool.month.split_once('-').context("invalid billing month")?;
        let m = m.parse::<u32>()?;
        let usage = gh.api.get(&format!("/{base}/{name}/settings/billing/usage?year={y}&month={m}"))?;
        let mut public = std::collections::BTreeMap::new();
        actions_bill(&usage, name, pool, |repo| {
            if let Some(value) = public.get(repo) {
                return *value;
            }
            // Unknown visibility counts against the estimate. Bound metadata
            // requests even for accounts with thousands of repositories.
            if public.len() >= 32 {
                return false;
            }
            let visible = gh.api.get(&format!("/repos/{repo}")).is_ok_and(|r| r["private"] == false);
            public.insert(repo.to_owned(), visible);
            visible
        })
    }

    fn run_url(&self, run_id: u64) -> String {
        format!("https://github.com/{}/actions/runs/{run_id}", self.repo)
    }
}

pub fn run(job: &Job, sig: &Signals) -> Result<Outcome> {
    if job.target.github_app.is_some() {
        super::github_app::project(job.target, job.repo.context("missing project")?, job.cwd)?;
    }
    let gh = Gh::before(job.target, job.deadline)?;
    gh.api.set_deadline(job.deadline);
    let snap = job.snapshot.context("no snapshot")?;
    if gh.app {
        gh.check()?;
    } else {
        ensure_private(job.target, &gh.push_url, &gh.token.get(job.deadline, true)?, &gh.api_base, job.deadline)?;
    }
    super::scratch::with_snapshot(job, &gh.push_url, &gh.token, |branch| {
        dispatch_and_follow(&gh, job, sig, branch, snap)
    })
}

fn interrupted() -> Option<Interrupt> {
    crate::signals::stopping().then_some(Interrupt::Stop)
}

fn dispatch_and_follow(gh: &Gh, job: &Job, sig: &Signals, branch: &str, snap: &Snapshot) -> Result<Outcome> {
    let t = job.target;
    let runs_on = t.runs_on.clone().map(toml_to_json).context("a github target needs runs_on")?;
    let (cache, cache_key, cache_restore) = cache_spec(job, snap);
    let nonce = crate::time::nonce();
    let spec = json!({
        // The project's scratch ref is writable by other contributors.
        // Pin checkout to the exact parentless snapshot we just pushed.
        "branch": if gh.app { snap.commit.as_str() } else { branch },
        "runs_on": runs_on,
        "timeout_minutes": super::job_limit_secs(max_job(job), job.timeout_secs, super::JOB_STEPS_SECS) / 60,
        "command": job.line,
        "dir": job.rel,
        "setup": t.setup.clone().unwrap_or_default(),
        "env": job.env.script(),
        "results":job.results.json()?,
        "fetch": job.fetch.join("\n"),
        "keep": job.keep.join("\n"),
        "input_run_id": job.input.map(|i| i.github_run.to_string()).unwrap_or_default(),
        "input_name": job.input.map(|i| i.artifact.clone()).unwrap_or_default(),
        "cache": cache,
        "cache_key": cache_key,
        "cache_restore": cache_restore,
        "nonce": nonce,
    });
    let body = json!({
        "ref": gh.branch,
        "inputs": { "run": job.id, "spec": spec.to_string() },
        "return_run_details": true,
    });
    // Recorded first: if xt dies mid-dispatch, whatever finds the run orphaned looks for it.
    job.state.record_ci(job.id, Event::IntendGithub)?;
    let posted = gh.api.post(&format!("/repos/{}/actions/workflows/{}/dispatches", gh.repo, gh.workflow), Some(&body));
    let received = match posted {
        Ok((_, answer)) => {
            let given = answer
                .as_ref()
                .and_then(|a| ["workflow_run_id", "run_id", "id"].iter().find_map(|k| a.get(*k)?.as_u64()));
            match given {
                Some(id) => Ok(Some(id)),
                None => gh.look_for_run(job.id, Duration::from_secs(120)),
            }
        }
        Err(e) if crate::proc::halt_of(&e).is_some() => Err(e),
        // The dispatch may have landed though its answer didn't. Never send twice.
        Err(e) => match gh.look_for_run(job.id, Duration::from_secs(60)) {
            Ok(Some(id)) => {
                note(job, "GitHub's answer to the dispatch was lost; found the run by its title");
                Ok(Some(id))
            }
            Ok(None) => Err(e),
            Err(search) => Err(search),
        },
    };
    let run_id = match received {
        Err(e) if crate::proc::halt_of(&e).is_some() => {
            // A stop can arrive before the run appears. Keep the original
            // outcome even if cleanup can't obtain an id in time.
            gh.api.for_cleanup();
            if let Ok(Some(id)) = gh.look_for_run(job.id, Duration::from_secs(15)) {
                job.state.record_ci(job.id, Event::GithubRun(id))?;
                end(gh, job, id);
            }
            return Err(e);
        }
        other => other?,
    };
    let Some(run_id) = run_id else {
        bail!("GitHub took the dispatch but no run named \"xt {}\" appeared", job.id);
    };
    job.state.record_ci(job.id, Event::GithubRun(run_id))?;
    note(job, &format!("GitHub run {}", gh.run_url(run_id)));

    let followed = match interrupted() {
        Some(why) => Ok(Followed::Interrupted(why)),
        None => follow(gh, job, sig, run_id),
    };
    match followed {
        Ok(Followed::Done(info)) => finish(gh, job, run_id, &info, &nonce),
        Ok(Followed::Interrupted(why)) => {
            end(gh, job, run_id);
            Ok(match why {
                Interrupt::Stop => Outcome::Cancelled,
                Interrupt::Deadline => Outcome::TimedOut,
            })
        }
        Err(e) => {
            end(gh, job, run_id);
            Err(e)
        }
    }
}

fn duration(job: &Value) -> Option<u64> {
    if job["conclusion"] == "skipped" && job["started_at"].is_null() {
        return Some(0);
    }
    job_seconds(job, "completed_at")
}

fn end(gh: &Gh, job: &Job, run_id: u64) {
    if let Err(e) = gh.stop_and_count(run_id).and_then(|s| job.state.record_ci(job.id, Event::Confirm(s))) {
        eprintln!("xt: couldn't confirm cleanup of GitHub run {run_id}: {e:#}");
    }
}

enum Followed {
    Done(Value),
    Interrupted(Interrupt),
}

fn follow(gh: &Gh, job: &Job, sig: &Signals, run_id: u64) -> Result<Followed> {
    let every = poll_every();
    let mut said_status = String::new();
    let mut said_steps = 0u64;
    let mut said_runner = false;
    // Right after a dispatch GitHub can answer 404 for the run for a while.
    let settle = Instant::now() + Duration::from_secs(90);
    loop {
        let jobs = gh.api.get_if_there(&format!("/repos/{}/actions/runs/{run_id}/jobs", gh.repo))?;
        match jobs.as_ref().and_then(|j| j["jobs"].as_array().and_then(|a| a.first())) {
            None if jobs.is_none() && Instant::now() > settle => {
                bail!("GitHub still has no run {run_id} a minute and a half after the dispatch")
            }
            None => {
                let run = gh.api.get_if_there(&format!("/repos/{}/actions/runs/{run_id}", gh.repo))?;
                if let Some(run) = run
                    && run["status"] == "completed"
                {
                    bail!(
                        "GitHub ended the run before it had a job ({})",
                        run["conclusion"].as_str().unwrap_or("no conclusion")
                    );
                }
            }
            Some(j) => {
                let status = j["status"].as_str().unwrap_or("").to_string();
                if status == "in_progress" {
                    job.startup.ready();
                }
                if status != said_status && matches!(status.as_str(), "queued" | "waiting" | "pending") {
                    note(job, "waiting for a runner");
                }
                said_status = status.clone();
                if let Some(runner) = j["runner_name"].as_str().filter(|r| !r.is_empty() && !said_runner) {
                    note(job, &format!("on runner {runner}"));
                    said_runner = true;
                }
                for step in j["steps"].as_array().into_iter().flatten() {
                    let n = step["number"].as_u64().unwrap_or(0);
                    // GitHub lists every step from the start, the ones to come as pending.
                    if n > said_steps && matches!(step["status"].as_str(), Some("in_progress" | "completed")) {
                        if step["conclusion"] != "skipped" {
                            note(job, &format!("step: {}", step["name"].as_str().unwrap_or("?")));
                        }
                        said_steps = n;
                    }
                }
                if status == "completed" {
                    return Ok(Followed::Done(j.clone()));
                }
            }
        }
        if let Some(why) = pause(sig, job.deadline, every) {
            return Ok(Followed::Interrupted(why));
        }
    }
}

fn finish(gh: &Gh, job: &Job, run_id: u64, info: &Value, nonce: &str) -> Result<Outcome> {
    let job_id = info["id"].as_u64().context("the job has no id")?;
    if let Some(secs) = duration(info) {
        job.state.record_ci(job.id, Event::Confirm(secs))?;
    }
    let path = format!("/repos/{}/actions/jobs/{job_id}/logs", gh.repo);
    let mut log = None;
    for _ in 0..15 {
        log = gh.api.download_if_there(&path)?;
        if log.is_some() {
            break;
        }
        crate::proc::sleep(Duration::from_secs(2), job.deadline)?;
    }
    let log = String::from_utf8_lossy(&log.context("GitHub has no log for the job")?).into_owned();
    let (lines, exit) = command_output(&log, nonce);
    {
        let mut out = std::io::stdout().lock();
        let mut file = job.log.lock().ok();
        for l in &lines {
            let _ = writeln!(out, "{l}");
            if let Some(f) = file.as_mut() {
                let _ = writeln!(f, "{l}");
            }
        }
    }
    let Some(code) = exit else {
        let tail: Vec<&str> = log.lines().map(strip_stamp).collect();
        for l in &tail[tail.len().saturating_sub(40)..] {
            eprintln!("  {l}");
        }
        bail!("the job ended ({}) before the command finished", info["conclusion"].as_str().unwrap_or("no conclusion"));
    };
    if job.results.enabled() {
        let receive = || -> Result<()> {
            let arts = gh.api.get(&format!("/repos/{}/actions/runs/{run_id}/artifacts", gh.repo))?;
            let name = format!("xt-results-{}", job.id);
            let url = arts["artifacts"]
                .as_array()
                .and_then(|a| a.iter().find(|x| x["name"] == name))
                .and_then(|x| x["archive_download_url"].as_str())
                .context("missing GitHub result bundle, check the xt setup github workflow and Python 3")?;
            let bytes = gh.api.result_archive(url)?;
            let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
            anyhow::ensure!(zip.len() == 1, "unexpected GitHub result bundle");
            let entry = zip.by_name("results.zip")?;
            let limit = crate::results::MAX_ARCHIVE;
            anyhow::ensure!(
                entry.is_file() && !entry.is_symlink() && entry.size() <= limit,
                "invalid GitHub result bundle"
            );
            let mut file = tempfile::tempfile()?;
            std::io::copy(&mut entry.take(limit + 1), &mut file)?;
            crate::results::accept(job, code, file)
        };
        if let Err(e) = receive() {
            crate::results::transport_error(job, code, e);
        }
    }
    if !job.fetch.is_empty() || !job.keep.is_empty() {
        let arts = gh.api.get(&format!("/repos/{}/actions/runs/{run_id}/artifacts", gh.repo))?;
        let named =
            |name: &str| arts["artifacts"].as_array().and_then(|a| a.iter().find(|x| x["name"] == name)).cloned();
        if !job.fetch.is_empty() {
            match named(&format!("xt-{}", job.id)).and_then(|x| x["archive_download_url"].as_str().map(String::from)) {
                Some(u) => unzip_into(&gh.api.download(&u)?, &job.fetch_dir())?,
                None => eprintln!("xt: no files came back"),
            }
        }
        if !job.keep.is_empty() {
            let name = keep_artifact(job.id);
            match named(&name) {
                Some(_) => {
                    job.state.record_ci(job.id, Event::Kept(&name))?;
                    if !job.quiet {
                        eprintln!("xt: kept files for a later run's --input {} (a day)", job.id);
                    }
                }
                None if code == 0 => eprintln!("xt: nothing was kept"),
                None => {}
            }
        }
    }
    Ok(Outcome::Exited(code))
}

/// The artifact a run's --keep files go to.
pub fn keep_artifact(run: &str) -> String {
    format!("xt-keep-{run}")
}

/// Unpack fetched files: plain files only, each through safe_join.
fn unzip_into(bytes: &[u8], out: &Path) -> Result<()> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).context("the fetched files aren't a zip")?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let is_link = entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000);
        if entry.is_dir() || is_link {
            continue;
        }
        let name = entry.name().to_string();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut data)?;
        write_fetched(out, &name, &data)?;
    }
    Ok(())
}

/// Drop a log line's leading timestamp ("2026-12-01T18:33:17.1234567Z ").
pub fn strip_stamp(line: &str) -> &str {
    let line = line.trim_start_matches('\u{feff}');
    match line.split_once(' ') {
        Some((stamp, rest))
            if stamp.len() >= 20
                && stamp.ends_with('Z')
                && stamp.as_bytes().get(10) == Some(&b'T')
                && stamp.as_bytes()[0].is_ascii_digit() =>
        {
            rest
        }
        _ if line.len() >= 20 && line.ends_with('Z') && line.as_bytes().get(10) == Some(&b'T') => "",
        _ => line,
    }
}

/// The command's lines from a job log, and its exit code if the step got that
/// far. The markers carry the run's nonce, which the command never sees, and
/// the end marker follows a newline of its own, dropped here.
pub fn command_output(log: &str, nonce: &str) -> (Vec<String>, Option<i32>) {
    let begin = format!("xt-begin {nonce}");
    let end_prefix = format!("xt-exit {nonce} ");
    let lines: Vec<&str> = log.lines().map(strip_stamp).collect();
    let Some(start) = lines.iter().position(|l| *l == begin) else { return (Vec::new(), None) };
    let body = &lines[start + 1..];
    let end = body.iter().rposition(|l| l.strip_prefix(&end_prefix).is_some_and(|n| n.trim().parse::<i32>().is_ok()));
    match end {
        Some(e) => {
            let code = body[e][end_prefix.len()..].trim().parse().ok();
            let mut out: Vec<String> = body[..e].iter().map(|s| s.to_string()).collect();
            if out.last().is_some_and(|l| l.is_empty()) {
                out.pop();
            }
            (out, code)
        }
        None => (body.iter().map(|s| s.to_string()).collect(), None),
    }
}

/// The longest the target lets a job run (a github target always has one).
fn max_job(job: &Job) -> u64 {
    super::max_job_secs(job.target).unwrap_or(super::GITHUB_JOB_SECS)
}

// Use gross compute value, before discounts, rather than adding raw
// durations from differently priced runners. Storage has a separate pool.
fn actions_bill(
    usage: &Value,
    owner: &str,
    pool: &crate::billing::Pool,
    mut public: impl FnMut(&str) -> bool,
) -> Result<crate::billing::Bill> {
    use anyhow::ensure;
    let mut by_sku = std::collections::BTreeMap::<String, f64>::new();
    let (mut gross, mut net, mut counted, mut runs, mut outside) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for item in usage["usageItems"].as_array().context("missing billing usageItems")? {
        let product = item["product"].as_str().context("missing billing product")?.to_ascii_lowercase();
        if !matches!(product.as_str(), "actions" | "sandbox") {
            continue;
        }
        if let Some(date) = item.get("date") {
            ensure!(date.as_str().is_some_and(|d| d.get(..7) == Some(&pool.month)), "billing period mismatch");
        }
        let sku = item["sku"].as_str().context("missing billing SKU")?;
        ensure!(sku.len() <= 128 && !sku.chars().any(char::is_control), "invalid billing SKU");
        let key = sku.to_ascii_lowercase().replace([' ', '-'], "_");
        let number =
            |field: &str| item[field].as_f64().filter(|n| n.is_finite() && *n >= 0.).context("invalid billing amount");
        if product == "sandbox" {
            if !key.contains("snapshot") {
                outside += number("grossAmount")?;
            }
            continue;
        }
        if !item["unitType"].as_str().context("missing billing unit")?.eq_ignore_ascii_case("minutes") {
            continue;
        }
        let minutes = number("quantity")?;
        let cost = number("grossAmount")?;
        let charged = number("netAmount")?;
        *by_sku.entry(sku.into()).or_default() += minutes;
        gross += cost;
        net += charged;
        let repo = item["repositoryName"].as_str().unwrap_or_default();
        let repo = repo
            .split_once('/')
            .map_or(Some(repo), |(org, r)| org.eq_ignore_ascii_case(owner).then_some(r))
            .filter(|r| crate::config::valid_name(r) && !matches!(*r, "." | ".."))
            .map(|r| format!("{owner}/{r}").to_ascii_lowercase());
        let dedicated = repo
            .as_ref()
            .is_some_and(|id| pool.members.iter().any(|t| t.repo.as_ref().is_some_and(|r| r.eq_ignore_ascii_case(id))));
        let standard = matches!(
            key.as_str(),
            "actions_linux"
                | "actions_linux_slim"
                | "actions_linux_arm"
                | "actions_windows"
                | "actions_macos"
                | "actions_macos_3_core"
        );
        if !dedicated && standard && charged == 0.0 && repo.as_deref().is_some_and(&mut public) {
            continue;
        }
        counted += minutes;
        if dedicated {
            runs += cost;
        } else {
            outside += cost;
        }
    }
    let total: f64 = by_sku.values().sum();
    let skus = by_sku.iter().map(|(k, v)| format!("{k} {v:.0}")).collect::<Vec<_>>();
    let micros = |value: f64| -> Result<u64> {
        let m = (value * 1_000_000.0).round();
        ensure!(m.is_finite() && m < u64::MAX as f64, "bill exceeds supported value");
        Ok(m as u64)
    };
    Ok(crate::billing::Bill {
        service: "GitHub",
        totals: crate::billing::Totals { runs_usd_micros: micros(runs)?, outside_usd_micros: micros(outside)? },
        summary: format!(
            "{total:.0} Actions minutes ({}), {counted:.0} counted before runner weighting, ${gross:.2} before included minutes, ${net:.2} charged",
            skus.join(", ")
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_commands_output_and_exit() {
        let log = "\u{feff}2026-12-01T18:00:00.0000000Z ##[group]Run set +e\n\
                   2026-12-01T18:00:01.0000000Z xt-begin n1\n\
                   2026-12-01T18:00:01.1000000Z hello\n\
                   2026-12-01T18:00:01.2000000Z xt-exit n1 0 (the command's own text)\n\
                   2026-12-01T18:00:01.2100000Z xt-exit=0\n\
                   2026-12-01T18:00:01.2500000Z \n\
                   2026-12-01T18:00:01.3000000Z xt-exit n1 7\n\
                   2026-12-01T18:00:01.4000000Z ::tok::\n";
        let (lines, code) = command_output(log, "n1");
        assert_eq!(lines, vec!["hello", "xt-exit n1 0 (the command's own text)", "xt-exit=0"]);
        assert_eq!(code, Some(7));
        assert_eq!(command_output(log, "other"), (Vec::<String>::new(), None));
    }

    #[test]
    fn output_without_a_trailing_newline_keeps_its_exit() {
        // printf hello, then the step's own newline and marker.
        let (lines, code) = command_output("xt-begin n\nhello\nxt-exit n 0\n", "n");
        assert_eq!((lines, code), (vec!["hello".to_string()], Some(0)));
        // echo hello: its newline, then the step's empty line, dropped.
        let (lines, code) = command_output("xt-begin n\nhello\n\nxt-exit n 3\n", "n");
        assert_eq!((lines, code), (vec!["hello".to_string()], Some(3)));
        let (lines, _) = command_output("xt-begin n\n\nxt-exit n 0\n", "n");
        assert!(lines.is_empty());
    }

    #[test]
    fn the_workflow_has_its_step() {
        let w = workflow();
        assert!(w.contains("          echo \"xt-begin $nonce\""));
        assert!(w.contains("XT_SPEC_NONCE: ${{ fromJSON(inputs.spec).nonce }}"));
        assert!(!w.contains("{{STEP}}"));
        assert!(!w.contains('\t'), "YAML gets spaces only");
    }

    #[test]
    fn billing_separates_the_runs_repo_and_treats_unknown_visibility_conservatively() {
        let cfg = crate::config::Config::parse("[targets.job]\nkind='github'\nrepo='o/r'\nruns_on='any'").unwrap();
        let pool = crate::billing::Pool::new(&cfg, "github", 0);
        let item = |repo: &str| {
            json!({"product":"Actions","sku":"actions_linux","date":"1970-01-05",
            "unitType":"Minutes","quantity":5,"grossAmount":0.03,"netAmount":0.0,"repositoryName":repo})
        };
        let mut lookups = vec![];
        let usage = json!({"usageItems":[item("o/R"),item("other"),item("o/../invalid"),item("other/r"),item("open")]});
        let bill = actions_bill(&usage, "O", &pool, |repo| {
            lookups.push(repo.to_owned());
            repo == "o/open"
        })
        .unwrap();
        assert_eq!(lookups, ["o/other", "o/open"]);
        assert_eq!(bill.totals.runs_usd_micros, 30000);
        assert_eq!(bill.totals.outside_usd_micros, 90000);
        for (key, value) in [("date", json!("1970-02-01")), ("quantity", json!(-1)), ("grossAmount", json!(null))] {
            let mut row = item("r");
            row[key] = value;
            assert!(actions_bill(&json!({"usageItems":[row]}), "o", &pool, |_| false).is_err());
        }
    }
}
