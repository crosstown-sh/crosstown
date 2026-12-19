//! CircleCI: one generic config in the runs repository, triggered through
//! API v2 with the run's spec. The snapshot goes to a scratch branch there.

use std::{
    io::Write,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{
    Job, Outcome, ResultsUnreachable,
    provider::{
        Interrupt, base64_encode, cache_spec, ensure_private, inline_step, job_seconds, note, pause, poll_every,
        write_fetched,
    },
};
use crate::{
    command::quote,
    config::Target,
    http::Api,
    signals::Signals,
    state::{
        RunMeta,
        ci::{Dispatch, Event},
    },
};

const CONFIG: &str = include_str!("circleci-config.yml");

/// Where CircleCI serves a job's artifacts. Since 19 December 2026 it answers
/// 404 to a request without the token.
pub const ARTIFACTS: &str = "https://output.circle-artifacts.com";

/// Where the run's tree carries xt's config (the pipeline definition's config file).
pub const CONFIG_PATH: &str = ".circleci/xt.yml";
const STEP: &str = include_str!("circleci-step.sh");

/// CircleCI caps a pipeline parameter at 512 characters, so the spec travels in
/// up to this many parts of PART characters.
const PARTS: usize = 64;
const PART: usize = 500;

/// The config file a runs repository needs, with the run step inlined.
pub fn config() -> String {
    let params: Vec<String> =
        (0..PARTS).map(|i| format!("  spec_{i:02}:\n    type: string\n    default: \"\"")).collect();
    let env: Vec<String> =
        (0..PARTS).map(|i| format!("            XT_SPEC_{i:02}: << pipeline.parameters.spec_{i:02} >>")).collect();
    inline_step(CONFIG, STEP, 12)
        .replace("{{SPEC_PARAMETERS}}", &params.join("\n"))
        .replace("{{SPEC_ENVIRONMENT}}", &env.join("\n"))
}

/// The spec cut into parameters spec_00, spec_01, ... that CircleCI accepts.
fn spec_parameters(spec: &str) -> Result<Vec<(String, String)>> {
    let parts: Vec<(String, String)> = spec
        .as_bytes()
        .chunks(PART)
        .enumerate()
        .map(|(i, c)| (format!("spec_{i:02}"), String::from_utf8_lossy(c).into_owned()))
        .collect();
    if parts.len() > PARTS {
        bail!(
            "the run's command and environment are too big for CircleCI's parameters ({} KB of {} KB)",
            spec.len() / 1024,
            PARTS * PART / 1024
        );
    }
    Ok(parts)
}

pub struct Cci {
    api: Api,
    project: String,
    definition: String,
    push_url: String,
    push_token: String,
    github_api: String,
}

impl Cci {
    pub fn new(t: &Target) -> Result<Cci> {
        Self::before(t, None)
    }

    fn before(t: &Target, deadline: Option<Instant>) -> Result<Cci> {
        let token = t.token_source().fetch_before(deadline)?.value;
        let push_token = t.push_token_source().fetch_before(deadline)?.value;
        let push_url = match (&t.push_url, &t.repo) {
            (Some(u), _) => u.clone(),
            (None, Some(r)) => format!("https://github.com/{r}.git"),
            (None, None) => bail!("a circleci target needs repo (the runs repository) or push_url"),
        };
        let mut api = Api::circleci(t.api_url.as_deref().unwrap_or("https://circleci.com/api/v2"), &token);
        // The artifact host needs the token too. A redirect from there to storage still drops it.
        api.trust_origin(t.artifacts_url.as_deref().unwrap_or(ARTIFACTS))?;
        api.trust_hosts(&t.credential_hosts);
        Ok(Cci {
            api,
            project: t.project.clone().context("a circleci target needs project")?,
            definition: t.definition_id.clone().context("a circleci target needs definition_id")?,
            push_url,
            push_token,
            github_api: t.github_api_url.clone().unwrap_or_else(|| "https://api.github.com".into()),
        })
    }

    pub fn cancel(&self, workflow: &str) -> Result<()> {
        self.api.post(&format!("/workflow/{workflow}/cancel"), None).map(|_| ())
    }

    /// A pipeline's workflows (none until CircleCI has made them).
    pub fn workflows(&self, pipeline: &str) -> Result<Vec<String>> {
        let w = self.api.get_if_there(&format!("/pipeline/{pipeline}/workflow"))?;
        Ok(w.and_then(|w| w["items"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|i| i["id"].as_str().map(String::from))
            .collect())
    }

    fn count(&self, workflow: &str) -> Result<u64> {
        let jobs = self.api.get(&format!("/workflow/{workflow}/job"))?;
        let list = jobs["items"].as_array().context("CircleCI hasn't reported jobs")?;
        match list.as_slice() {
            [j] if terminal(&j["status"]) => duration(j).context("CircleCI hasn't reported job duration"),
            _ => bail!("CircleCI hasn't confirmed the end of the job"),
        }
    }

    fn stop_and_count(&self, workflow: &str) -> Result<u64> {
        self.api.for_cleanup();
        self.cancel(workflow)?;
        let end = Instant::now() + Duration::from_secs(60);
        while Instant::now() < end {
            let w = self.api.get(&format!("/workflow/{workflow}"))?;
            if terminal(&w["status"]) {
                return self.count(workflow);
            }
            self.api.pause(Duration::from_secs(2))?;
        }
        bail!("CircleCI hasn't confirmed that workflow {workflow} ended")
    }

    /// A lost POST response leaves no pipeline id. Match the unique scratch
    /// branch AND the exact snapshot commit before acting on a listing.
    fn find_pipeline(&self, m: &RunMeta) -> Result<String> {
        let branch = format!("xt/{}", m.id);
        let tree = m.tree.as_deref().context("missing snapshot commit")?;
        let list = self.api.get(&format!("/project/{}/pipeline?branch=xt%2F{}", self.project, m.id))?;
        let matches: Vec<_> = list["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["vcs"]["branch"] == branch && p["vcs"]["revision"] == tree)
            .collect();
        match matches.as_slice() {
            [p] if list["next_page_token"].is_null() => Ok(p["id"].as_str().context("no pipeline id")?.to_owned()),
            _ => bail!("CircleCI hasn't identified a unique pipeline for {branch}"),
        }
    }

    pub fn recover(&self, m: &RunMeta, dispatch: &Dispatch, cancel: bool) -> Result<u64> {
        let pipeline = match &dispatch.circleci_pipeline {
            Some(id) => id.clone(),
            None => self.find_pipeline(m)?,
        };
        let info = self.api.get(&format!("/pipeline/{pipeline}"))?;
        if info["id"] != pipeline {
            bail!("CircleCI returned a different pipeline");
        }
        if info["state"] == "errored" {
            return Ok(0);
        }
        let workflows = self.workflows(&pipeline)?;
        let [wf] = workflows.as_slice() else { bail!("CircleCI hasn't identified one workflow for {pipeline}") };
        if dispatch.circleci_workflow.as_ref().is_some_and(|saved| saved != wf) {
            bail!("CircleCI workflow doesn't match the dispatch");
        }
        let w = self.api.get(&format!("/workflow/{wf}"))?;
        if terminal(&w["status"]) {
            self.count(wf)
        } else if cancel {
            self.stop_and_count(wf)
        } else {
            bail!("CircleCI workflow {wf} hasn't finished")
        }
    }

    pub fn check(&self) -> Result<String> {
        let me = self.api.get("/me")?;
        Ok(format!("token for {}; project {}", me["login"].as_str().unwrap_or("?"), self.project))
    }

    /// Every artifact of a job, across pages: (path, url).
    fn artifacts(&self, number: u64) -> Result<Vec<(String, String)>> {
        let mut items = Vec::new();
        let mut page: Option<String> = None;
        for _ in 0..100 {
            let path = match &page {
                Some(token) => format!("/project/{}/{number}/artifacts?page-token={token}", self.project),
                None => format!("/project/{}/{number}/artifacts", self.project),
            };
            let arts = self.api.get(&path)?;
            items.extend(
                arts["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| Some((a["path"].as_str()?.to_string(), a["url"].as_str()?.to_string()))),
            );
            page = arts["next_page_token"].as_str().filter(|t| !t.is_empty()).map(String::from);
            if page.is_none() {
                return Ok(items);
            }
        }
        bail!("CircleCI's artifact list for job {number} didn't end")
    }
}

/// The spec as shell assignments, base64 so CircleCI's text substitution can't break the config.
fn spec(job: &Job, branch: &str, cache: &str) -> Result<String> {
    let t = job.target;
    let fields = [
        ("XT_RUN_ID", job.id.to_string()),
        ("XT_SPEC_BRANCH", branch.to_string()),
        ("XT_SPEC_COMMAND", job.line.to_string()),
        ("XT_SPEC_DIR", job.rel.to_string()),
        ("XT_SPEC_SETUP", t.setup.clone().unwrap_or_default()),
        ("XT_SPEC_ENV", job.env.script()),
        ("XT_SPEC_RESULTS", job.results.json()?),
        ("XT_SPEC_FETCH", job.fetch.join("\n")),
        ("XT_SPEC_CACHE", cache.to_string()),
        ("XT_SPEC_LIMIT", super::command_limit_secs(max_job(job), job.timeout_secs).to_string()),
    ];
    let script: String = fields.iter().map(|(k, v)| format!("{k}={}\n", quote(v))).collect();
    Ok(base64_encode(script.as_bytes()))
}

pub fn run(job: &Job, sig: &Signals) -> Result<Outcome> {
    let cci = Cci::before(job.target, job.deadline)?;
    cci.api.set_deadline(job.deadline);
    let snap = job.snapshot.context("no snapshot")?;
    ensure_private(job.target, &cci.push_url, &cci.push_token, &cci.github_api, job.deadline)?;
    super::scratch::with_snapshot(
        job,
        &cci.push_url,
        &crate::credential::Bearer::fixed(cci.push_token.clone()),
        |branch| trigger_and_follow(&cci, job, sig, branch, snap),
    )
}

fn trigger_and_follow(
    cci: &Cci,
    job: &Job,
    sig: &Signals,
    branch: &str,
    snap: &crate::snapshot::Snapshot,
) -> Result<Outcome> {
    let t = job.target;
    let (cache, cache_key, cache_restore) = cache_spec(job, snap);
    let machine = t.executor.as_deref() == Some("machine");
    let mut parameters = json!({
        "run": job.id,
        "machine": machine,
        "image": t.image.clone().unwrap_or_else(|| if machine { "ubuntu-2404:current".into() } else { "cimg/base:current".into() }),
        "resource_class": t.resource_class.clone().unwrap_or_else(|| "medium".into()),
        "cache": cache != "none",
        "cache_key": if cache_key.is_empty() { "xt-none".to_string() } else { cache_key },
        "cache_restore": if cache_restore.is_empty() { "xt-none".to_string() } else { cache_restore },
        // CircleCI stops a step after 10 minutes without output, and a long link is quiet
        // for longer. The step's own limit (XT_SPEC_LIMIT) bounds the command instead.
        "no_output": format!("{}m", super::job_limit_secs(max_job(job), job.timeout_secs, super::JOB_STEPS_SECS).div_ceil(60)),
    });
    for (k, v) in spec_parameters(&spec(job, branch, &cache)?)? {
        parameters[k] = Value::String(v);
    }
    let body = json!({
        "definition_id": cci.definition,
        "config": { "branch": branch },
        "checkout": { "branch": branch },
        "parameters": parameters,
    });
    job.state.record_ci(job.id, Event::IntendCircle)?;
    // Sent once: a trigger whose answer is lost isn't sent again (it may have started).
    let (_, answer) =
        cci.api.post(&format!("/project/{}/pipeline/run", cci.project), Some(&body)).with_context(|| {
            format!("triggering the pipeline (if CircleCI started it anyway, its parameter run is {})", job.id)
        })?;
    let answer = answer.context("CircleCI took the trigger but didn't say which pipeline")?;
    let pipeline = answer["id"].as_str().context("CircleCI's answer has no pipeline id")?.to_string();
    // Recorded at once, so whatever finds this run orphaned can stop the pipeline.
    job.state.record_ci(job.id, Event::Pipeline(&pipeline))?;
    note(job, &format!("CircleCI pipeline {} (number {})", pipeline, answer["number"]));

    let mut workflow: Option<String> = None;
    let followed = follow(cci, job, sig, &pipeline, &mut workflow);
    match followed {
        Ok(Ok(last)) => finish(cci, job, &last),
        Ok(Err(why)) => {
            end(cci, job, &pipeline, workflow.as_deref());
            Ok(match why {
                Interrupt::Stop => Outcome::Cancelled,
                Interrupt::Deadline => Outcome::TimedOut,
            })
        }
        Err(e) => {
            end(cci, job, &pipeline, workflow.as_deref());
            Err(e)
        }
    }
}

/// Follow a pipeline to its job's end: Ok(job) when it ended, Err(why) when xt
/// was stopped or ran out of time first.
fn follow(
    cci: &Cci,
    job: &Job,
    sig: &Signals,
    pipeline: &str,
    workflow: &mut Option<String>,
) -> Result<std::result::Result<Value, Interrupt>> {
    let every = poll_every();
    let mut said = String::new();
    let started = Instant::now();
    loop {
        if crate::signals::stopping() {
            return Ok(Err(Interrupt::Stop));
        }
        if workflow.is_none() {
            let p = cci.api.get_if_there(&format!("/pipeline/{pipeline}"))?;
            if let Some(p) = &p
                && p["state"] == "errored"
            {
                let why: Vec<&str> =
                    p["errors"].as_array().into_iter().flatten().filter_map(|e| e["message"].as_str()).collect();
                bail!("CircleCI couldn't start the pipeline: {}", why.join("; "));
            }
            *workflow = cci.workflows(pipeline)?.into_iter().next();
            if let Some(id) = workflow.as_deref() {
                job.state.record_ci(job.id, Event::Workflow(id))?;
            } else if started.elapsed().as_secs() > 120 {
                bail!("CircleCI made no workflow for pipeline {pipeline} in two minutes");
            }
        }
        if let Some(id) = workflow.as_deref() {
            let jobs = cci.api.get(&format!("/workflow/{id}/job"))?;
            if let Some(j) = jobs["items"].as_array().and_then(|a| a.first()) {
                let status = j["status"].as_str().unwrap_or("").to_string();
                if status != said {
                    match status.as_str() {
                        "running" => {
                            job.startup.ready();
                            note(job, "running")
                        }
                        "queued" | "not_running" | "blocked" => note(job, "waiting for a machine"),
                        _ => {}
                    }
                    said = status.clone();
                }
                if terminal(&j["status"]) {
                    return Ok(Ok(j.clone()));
                }
            }
        }
        if let Some(why) = pause(sig, job.deadline, every) {
            return Ok(Err(why));
        }
    }
}

fn terminal(status: &Value) -> bool {
    matches!(
        status.as_str(),
        Some("success" | "failed" | "canceled" | "infrastructure_fail" | "timedout" | "not_run" | "terminated-unknown")
    )
}

fn duration(job: &Value) -> Option<u64> {
    if job["status"] == "not_run" && job["started_at"].is_null() {
        return Some(0);
    }
    job_seconds(job, "stopped_at")
}

fn end(cci: &Cci, job: &Job, pipeline: &str, workflow: Option<&str>) {
    cci.api.for_cleanup();
    let stop = || -> Result<u64> {
        if let Some(wf) = workflow {
            return cci.stop_and_count(wf);
        }
        let until = Instant::now() + Duration::from_secs(60);
        while Instant::now() < until {
            if cci.api.get(&format!("/pipeline/{pipeline}"))?["state"] == "errored" {
                return Ok(0);
            }
            match cci.workflows(pipeline)?.as_slice() {
                [wf] => return cci.stop_and_count(wf),
                [] => cci.api.pause(Duration::from_secs(2))?,
                _ => bail!("multiple workflows for pipeline {pipeline}"),
            }
        }
        bail!("CircleCI showed no workflow for pipeline {pipeline} to cancel")
    };
    if let Err(e) = stop().and_then(|s| job.state.record_ci(job.id, Event::Confirm(s))) {
        eprintln!("xt: couldn't confirm cleanup of CircleCI pipeline {pipeline}: {e:#}");
    }
}

fn finish(cci: &Cci, job: &Job, last: &Value) -> Result<Outcome> {
    if let Some(secs) = duration(last) {
        job.state.record_ci(job.id, Event::Confirm(secs))?;
    }
    let number = last["job_number"].as_u64().context("the job has no number")?;
    let status = last["status"].as_str().unwrap_or("?");
    // The job has ended. What xt can't fetch now is unreachable, not a failed run.
    let unreachable =
        || ResultsUnreachable(format!("CircleCI job {number} ended ({status}), but its results are unreachable"));
    let download = |url: &str| cci.api.download(url).with_context(unreachable);
    let items = cci.artifacts(number).with_context(unreachable)?;
    let find = |p: &str| items.iter().find(|(path, _)| path == p).map(|(_, u)| u.clone());
    if let Some(url) = find("xt/log.txt") {
        let log = download(&url)?;
        let _ = std::io::stdout().write_all(&log);
        if let Ok(mut f) = job.log.lock() {
            let _ = f.write_all(&log);
        }
    }
    let Some(url) = find("xt/exit-code") else {
        bail!("the job ended ({status}) before the command finished");
    };
    let code: i32 = String::from_utf8_lossy(&download(&url)?).trim().parse().context("a bad exit-code")?;
    if job.results.enabled() {
        let receive = || -> Result<()> {
            let url = find("xt/results.zip").context("no CircleCI results, check the job config and Python 3")?;
            let data = cci.api.result_archive(&url)?;
            crate::results::accept(job, code, std::io::Cursor::new(data))
        };
        if let Err(e) = receive() {
            crate::results::transport_error(job, code, e);
        }
    }
    for (path, url) in &items {
        if let Some(rel) = path.strip_prefix("xt/files/") {
            write_fetched(&job.fetch_dir(), rel, &download(url)?)?;
        }
    }
    Ok(Outcome::Exited(code))
}

/// The longest the target lets a job run (a circleci target always has one).
fn max_job(job: &Job) -> u64 {
    super::max_job_secs(job.target).unwrap_or(super::CIRCLECI_JOB_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spec_splits_into_parts_circleci_accepts() {
        let parts = spec_parameters(&"x".repeat(1201)).unwrap();
        assert_eq!(
            parts.iter().map(|(k, v)| (k.as_str(), v.len())).collect::<Vec<_>>(),
            [("spec_00", 500), ("spec_01", 500), ("spec_02", 201)]
        );
        assert!(spec_parameters(&"x".repeat(PARTS * PART + 1)).is_err());
        let c = config();
        assert!(
            c.contains("  spec_63:\n    type: string") && c.contains("XT_SPEC_00: << pipeline.parameters.spec_00 >>")
        );
        assert!(!c.contains("{{"));
    }

    #[test]
    fn the_config_has_its_step() {
        let c = config();
        assert!(c.contains("            (umask 077 && printf '%s' \"$spec\" | base64 -d"));
        assert!(!c.contains("{{STEP}}") && !c.contains('\t'));
    }
}
