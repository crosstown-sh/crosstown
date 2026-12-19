pub mod circleci;
pub mod container;
pub mod github;
pub(crate) mod github_app;
pub mod local;
pub mod oci_sign;
pub mod oracle;
mod provider;
pub(crate) mod scratch;
pub use provider::{base64_decode, base64_encode};
pub mod ssh;
pub mod vm;

use std::{
    fs::File,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Child, Command, ExitStatus},
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

use crate::{
    config::Target,
    signals::Signals,
    snapshot::{Repo, Snapshot},
    state::State,
};

/// The far side of an ssh target, and the fetcher on this machine.
pub const RUN_SCRIPT: &str = include_str!("xt-run.sh");

/// GitHub stops a job after 6 hours: a github target's longest job unless it says less.
pub const GITHUB_JOB_SECS: u64 = 360 * 60;
/// CircleCI's Free plan stops a job after an hour (Performance 3 h, Scale 5 h): a
/// circleci target's longest job unless it says otherwise.
pub const CIRCLECI_JOB_SECS: u64 = 60 * 60;
/// Room for the steps around the command: checkout, the cache, uploading results.
pub const JOB_STEPS_SECS: u64 = 10 * 60;

/// The longest a job may bill on a target that isn't your own: a provider's job
/// (its max_job_minutes, else the provider's own limit), or a rented machine's run with
/// its start, linger and stop. None for your own machines.
pub fn max_job_secs(t: &Target) -> Option<u64> {
    t.connector().max_job_secs(t)
}

/// What a job bills beyond its command: a provider job's own steps, or a rented
/// machine's start, linger and stop.
pub fn steps_secs(t: &Target) -> u64 {
    t.connector().steps_secs(t)
}

/// The longest a provider's job for a run with this timeout can last, where jobs stop at
/// `max_job_secs`, so the minutes it can bill are known before it starts. Without a
/// timeout, that's the longest job. GitHub's job gets it as its timeout; CircleCI's step
/// stops the setup and the command at `command_limit_secs`, inside it.
pub fn job_limit_secs(max_job_secs: u64, timeout_secs: Option<u64>, steps_secs: u64) -> u64 {
    timeout_secs.map_or(max_job_secs, |s| (s.div_ceil(60) * 60 + steps_secs).min(max_job_secs))
}

/// How long the setup and the command may take inside a provider's job.
pub fn command_limit_secs(max_job_secs: u64, timeout_secs: Option<u64>) -> u64 {
    job_limit_secs(max_job_secs, timeout_secs, JOB_STEPS_SECS).saturating_sub(JOB_STEPS_SECS)
}

/// Why a run with this timeout can't go where jobs stop at `max_job_secs`: the provider
/// would stop it first.
pub fn too_long(max_job_secs: u64, timeout_secs: Option<u64>, steps_secs: u64) -> Option<String> {
    let s = timeout_secs?;
    let most = crate::duration::format(max_job_secs.saturating_sub(steps_secs));
    (s.div_ceil(60) * 60 + steps_secs > max_job_secs).then(|| {
        if steps_secs == JOB_STEPS_SECS {
            format!(
                "stops a job after {} min (max_job_minutes), so a run's timeout there is at most {most}",
                max_job_secs / 60
            )
        } else {
            // A rented machine: max_job_minutes is the run itself, without the start and linger.
            format!("holds its machine for one run at most {most} (max_job_minutes), so a run's timeout there is at most that")
        }
    })
}

/// The helper is immutable. Clients running different releases can coexist.
pub fn script_sum() -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, RUN_SCRIPT.as_bytes());
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub enum Outcome {
    Exited(i32),
    Cancelled,
    TimedOut,
}

/// The provider's job ended, but xt couldn't fetch what it left behind: its
/// log, exit code or files. This isn't a failed run, since the job's own
/// record still has them. It's added as context, so a stop or the deadline
/// underneath still counts as one.
#[derive(Debug)]
pub struct ResultsUnreachable(pub String);

impl std::fmt::Display for ResultsUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl ResultsUnreachable {
    /// Whether this error, or one it wraps, is a provider's results being unreachable.
    pub fn found_in(e: &anyhow::Error) -> bool {
        e.downcast_ref::<ResultsUnreachable>().is_some()
    }
}

/// Everything a kind needs to run one command.
pub struct Job<'a> {
    pub toolchains: &'a [crate::software::managed::Offer],
    pub startup: crate::placement::startup::Clock,
    pub results: crate::results::Spec,
    pub lease: Option<&'a crate::lease::Lease>,
    pub tty: bool,
    pub session: bool,
    pub id: &'a str,
    pub target_name: &'a str,
    pub target: &'a Target,
    pub slot: u32,
    pub workspace: &'a str,
    pub cache_key: Option<&'a str>,
    pub repo: Option<&'a Repo>,
    pub snapshot: Option<&'a Snapshot>,
    pub no_source: bool,
    pub cwd: &'a Path,
    pub rel: &'a str,
    pub line: &'a str,
    pub env: &'a EnvSet,
    pub fetch: &'a [String],
    pub keep: &'a [String],
    pub input: Option<&'a Input>,
    pub out: &'a Path,
    pub deadline: Option<Instant>,
    pub timeout_secs: Option<u64>,
    /// The least memory the machine may have, in GB (an oracle target's).
    pub min_memory_gbs: Option<f64>,
    pub state: &'a State,
    pub log: Arc<Mutex<File>>,
    pub quiet: bool,
}

impl Job<'_> {
    /// Keep a broad fetch glob from overwriting already verified bytes.
    pub fn fetch_dir(&self) -> std::path::PathBuf {
        if self.results.has_artifacts() { self.out.join("fetched") } else { self.out.to_owned() }
    }
}

/// Files an earlier run kept on a GitHub runs repository (--keep), for this run (--input).
#[derive(Debug, Clone)]
pub struct Input {
    /// The xt run that kept them.
    pub run: String,
    /// Its GitHub run, which holds the files as an artifact.
    pub github_run: u64,
    pub artifact: String,
    /// The runs repository, owner/name.
    pub repo: String,
    /// The commit of the tree that run was sent, when its xt recorded it.
    pub tree: Option<String>,
}

/// The command's environment, as a file a shell sources with `set -a`.
#[derive(Default)]
pub struct EnvSet {
    /// Sent as they are.
    pub literal: Vec<(String, String)>,
    pub secrets: Vec<(String, zeroize::Zeroizing<String>)>,
    /// Resolved only inside the job by the adapter. Never part of script().
    pub provider_secrets: Option<Vec<String>>,
    /// The target's own settings: the far shell expands $VAR in them.
    pub expanding: Vec<(String, String)>,
}

impl EnvSet {
    pub fn script(&self) -> String {
        let mut s = String::new();
        for (k, v) in
            self.literal.iter().map(|(k, v)| (k, v.as_str())).chain(self.secrets.iter().map(|(k, v)| (k, v.as_str())))
        {
            s.push_str(&format!("{k}='{}'\n", v.replace('\'', r"'\''")));
        }
        for (k, v) in &self.expanding {
            let v = v.replace('\\', r"\\").replace('"', "\\\"").replace('`', "\\`");
            s.push_str(&format!("{k}=\"{v}\"\n"));
        }
        s
    }
}

pub enum Waited {
    Exited(ExitStatus),
    Stop(i32),
    Deadline,
}

/// Wait for a child, a stop signal, or the deadline, whichever comes first.
pub fn wait_child(child: &mut Child, sig: &Signals, deadline: Option<Instant>) -> Result<Waited> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Waited::Exited(status));
        }
        if let Some(s) = sig.stop() {
            return Ok(Waited::Stop(s));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(Waited::Deadline);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait up to `limit` for a child to end.
pub fn wait_for(child: &mut Child, limit: Duration) -> Result<Option<ExitStatus>> {
    let end = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= end {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// Let the output threads finish, but don't hang on a pipe something else holds open.
pub fn join_all(handles: Vec<JoinHandle<()>>) -> bool {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end && !handles.iter().all(JoinHandle::is_finished) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut complete = true;
    for h in handles {
        complete &= h.is_finished() && h.join().is_ok();
    }
    complete
}

/// Run a command whose stdout is a tar, and unpack it into `out`.
pub fn fetch_with(mut source: Command, out: &Path, deadline: Option<Instant>) -> Result<()> {
    std::fs::create_dir_all(out).with_context(|| format!("can't make {}", out.display()))?;
    let mut tar = Command::new("tar");
    tar.args(["-xf", "-", "-C"]).arg(out);
    crate::proc::pipeline(&mut source, &mut tar, deadline)
        .with_context(|| format!("fetching files into {} failed", out.display()))
}

/// The run script, written into the state dir for local use.
pub fn local_script(state: &State) -> Result<std::path::PathBuf> {
    let path = state.root.join(format!("xt-run-{}.sh", script_sum()));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(RUN_SCRIPT) {
        crate::state::write_atomic(&path, RUN_SCRIPT.as_bytes())?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreachable_results_are_found_under_more_context_and_a_halt_stays_a_halt() {
        use anyhow::Context;
        let fetch: anyhow::Result<()> = Err(anyhow::anyhow!("CircleCI answered 404 to GET https://a.example/x"));
        let e = fetch.context(ResultsUnreachable("job 7 ended".into())).context("in the scratch branch").unwrap_err();
        assert!(ResultsUnreachable::found_in(&e));
        assert_eq!(
            format!("{e:#}"),
            "in the scratch branch: job 7 ended: CircleCI answered 404 to GET https://a.example/x"
        );
        assert!(!ResultsUnreachable::found_in(&anyhow::anyhow!("job 7 failed")));
        let halted: anyhow::Result<()> = Err(crate::proc::Halt::Stopped.into());
        let e = halted.context(ResultsUnreachable("job 7 ended".into())).unwrap_err();
        assert_eq!(crate::proc::halt_of(&e), Some(crate::proc::Halt::Stopped));
    }

    #[test]
    fn a_jobs_limit_is_its_timeout_and_steps_up_to_the_longest_job() {
        let hour = 60 * 60;
        let steps = JOB_STEPS_SECS;
        assert_eq!(job_limit_secs(hour, None, steps), hour, "no timeout: the provider stops it");
        assert_eq!(job_limit_secs(hour, Some(20 * 60 + 1), steps), 31 * 60, "minutes up, then the steps");
        assert_eq!(command_limit_secs(hour, None), 50 * 60);
        assert_eq!(command_limit_secs(hour, Some(20 * 60)), 20 * 60);
        assert_eq!(too_long(hour, Some(50 * 60), steps), None);
        assert_eq!(too_long(hour, None, steps), None);
        let why = too_long(hour, Some(50 * 60 + 1), steps).unwrap();
        assert_eq!(why, "stops a job after 60 min (max_job_minutes), so a run's timeout there is at most 50m00s");
        assert_eq!(job_limit_secs(hour, Some(2 * hour), steps), hour, "never past what the provider allows");
    }
}
