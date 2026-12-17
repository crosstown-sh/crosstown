//! A machine you rent from Oracle Cloud: an instance that already exists (crosstown
//! never creates or deletes one), started for a run and left to stop. Running, it
//! is an ssh target (ssh.rs). Its own watchdog stops it through Oracle's API when
//! its lease lapses, so an xt that goes away leaves nothing billing for long.
//!
//! A run:
//!   1. a session record with its pending charge, before any call that can cost;
//!   2. the instance read; if stopped, resized only when its size isn't the one
//!      wanted, then started, each size in order while Oracle has no room for it.
//!      A 409 while the instance changes is retried, never counted as a refusal;
//!   3. RUNNING, ssh answering, the machine's lease taken for this run;
//!   4. the run, over ssh, with the lease renewed every minute;
//!   5. the lease released with the linger. The session stays open until the
//!      machine is seen stopped.
//!
//! Oracle bills from start to stop, so the ledger counts sessions, not runs, at list
//! price. An open session counts at its bound: the latest it can still be running.

pub(crate) mod allowance;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Job, oci_sign::Signer, ssh::Remote};
use crate::{
    config::{Config, Kind, Shape, Target},
    duration,
    http::{Api, Method},
    proc,
    state::{LedgerEntry, State, write_atomic},
    time,
};

/// The longest one run may hold the machine unless max_job_minutes says otherwise:
/// the watchdog's cap on one holder.
pub const MAX_RUN_SECS: u64 = 4 * 3600;
/// Starting: a resize, the start, and ssh answering (about 100 s after a resize).
pub const START_SECS: u64 = 180;
/// After the linger: the watchdog's minute and the stop.
pub const STOP_SLACK_SECS: u64 = 90;
/// How long a target with no room at Oracle is held, so runs go elsewhere meanwhile.
pub const UNAVAILABLE_HOLD_SECS: u64 = 900;
/// The exit code of a run that couldn't get the machine (sysexits' EX_UNAVAILABLE).
pub const UNAVAILABLE: i32 = 69;
/// How long a start refused while the instance changes (409) is tried again.
const CONFLICT_SECS: u64 = 600;
/// How long to wait for a state, a new size, or ssh.
const WAIT_SECS: u64 = 300;
const DEFAULT_TTL: u64 = 300;
const DEFAULT_LINGER: u64 = 600;
/// A session still running this long past its bound is stopped as an orphan.
const ORPHAN_GRACE_SECS: u64 = 120;

/// The run couldn't have the machine: Oracle had no room at any size, or something
/// crosstown doesn't own holds it.
#[derive(Debug)]
pub struct Unavailable(pub String);

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unavailable {}

pub fn ttl_secs(t: &Target) -> u64 {
    t.lease_ttl.as_deref().and_then(|d| duration::parse(d).ok()).unwrap_or(DEFAULT_TTL)
}

pub fn linger_secs(t: &Target) -> u64 {
    t.linger.as_deref().and_then(|d| duration::parse(d).ok()).unwrap_or(DEFAULT_LINGER)
}

/// Whether a size with `gbs` of memory meets a run's floor of `floor` GB.
pub fn has_memory(gbs: f64, floor: f64) -> bool {
    gbs + 0.01 >= floor
}

/// The machine's own ceiling on how long it stays up, if the target names it.
pub fn uptime_max_secs(t: &Target) -> Option<u64> {
    t.uptime_max.as_deref().and_then(|d| duration::parse(d).ok())
}

/// What a run bills beyond its command: the start, the linger after it, and the stop.
pub fn overhead_secs(t: &Target) -> u64 {
    START_SECS + linger_secs(t) + STOP_SLACK_SECS
}

/// How long a run may hold the machine: its timeout, never past max_job_minutes.
fn run_limit(t: &Target, timeout_secs: Option<u64>) -> u64 {
    let max = t.max_job_minutes.map_or(MAX_RUN_SECS, |m| m * 60);
    timeout_secs.map_or(max, |s| s.min(max))
}

// Sessions: from a start to a stop, what Oracle bills.

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// The run that started it.
    pub id: String,
    /// When it was started, or about to be: its charge counts from here.
    pub started: u64,
    pub ocpus: f64,
    pub memory_gbs: f64,
    /// The latest it can be running until, as far as xt knows: its charge counts to
    /// here until it is seen stopped.
    pub bound: u64,
    /// It may have run: set before the start is asked for, cleared only by Oracle's
    /// refusal, so a lost answer is never taken for nothing having run.
    pub may_have_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
}

impl Session {
    fn shape(&self) -> Shape {
        Shape { ocpus: self.ocpus, memory_gbs: self.memory_gbs }
    }

    /// What it costs if it ran from its start to `until`.
    pub fn cost_to(&self, t: &Target, until: u64) -> f64 {
        let secs = until.saturating_sub(self.started);
        secs as f64 / 60.0 * t.shape_price_minute(self.shape())
    }
}

fn session_path(state: &State, name: &str) -> std::path::PathBuf {
    state.root.join("machines").join(format!("{name}.json"))
}

pub fn read_session(state: &State, name: &str) -> Option<Session> {
    serde_json::from_slice(&std::fs::read(session_path(state, name)).ok()?).ok()
}

fn write_session(state: &State, name: &str, s: &Session) -> Result<()> {
    // A session that can't be recorded isn't started (DESIGN 3.2).
    write_atomic(&session_path(state, name), &serde_json::to_vec_pretty(s)?).context("can't record the session")
}

/// Close a session seen stopped at `seen`: charge it to its bound or `seen`, whichever
/// is first, unless Oracle refused its start.
fn close_session(state: &State, name: &str, t: &Target, s: &Session, seen: u64) -> Result<f64> {
    let stop = seen.min(s.bound).max(s.started);
    let _guard = state.lock("machines/compute.lock")?;
    let until = if s.may_have_run { stop } else { s.started };
    let mut from = s.started;
    let mut cost = 0.;
    loop {
        let end = until.min(allowance::next_month(from));
        let secs = end - from;
        let part = secs as f64 / 60. * t.shape_price_minute(s.shape());
        cost += part;
        state.ledger_session(
            &time::month(from),
            &LedgerEntry {
                warm_pool: false,
                warm_parent: None,
                unpriced: false,
                account: None,
                principal: None,
                usd_micros: 0,
                run: s.id.clone(),
                target: name.into(),
                provider: t.provider_name(name),
                seconds: secs,
                billed_minutes: part,
                session_started: Some(s.started),
                core_seconds: Some(secs as f64 * s.ocpus),
                gb_seconds: Some(secs as f64 * s.memory_gbs),
            },
        )?;
        if end >= until {
            break;
        }
        from = end;
    }
    std::fs::remove_file(session_path(state, name)).context("can't close the session")?;
    Ok(cost)
}

/// What open sessions may still cost, per pool: each at its bound.
pub fn held(cfg: &Config, state: &State) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for (name, t) in cfg.targets.iter().filter(|(_, t)| t.kind == Kind::Oracle) {
        if let Some(s) = read_session(state, name).filter(|s| s.may_have_run) {
            *out.entry(t.provider_name(name)).or_insert(0.0) += s.cost_to(t, s.bound);
        }
    }
    out
}

// The instance, through Oracle's API.

#[derive(Debug, Clone)]
pub struct Instance {
    pub state: String,
    pub ocpus: f64,
    pub memory_gbs: f64,
    pub ad: String,
}

impl Instance {
    fn is(&self, s: Shape) -> bool {
        (self.ocpus - s.ocpus).abs() < 0.01 && (self.memory_gbs - s.memory_gbs).abs() < 0.01
    }
}

enum Started {
    Yes,
    /// Oracle refused: its status, code and message.
    Refused(u16, String, String),
}

pub struct Vm<'a> {
    name: &'a str,
    t: &'a Target,
    state: &'a State,
    api: Api,
    signer: Arc<Signer>,
    base: String,
    path: String,
    quiet: bool,
}

/// Oracle's error code and message, from an error answer.
fn oracle_error(v: &Value) -> (String, String) {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    (s("code"), s("message"))
}

/// Oracle has no room for this size now. It answers "Out of host capacity" as a 500.
fn is_capacity(status: u16, code: &str, message: &str) -> bool {
    status >= 500 && (message.to_ascii_lowercase().contains("capacity") || code == "OutOfHostCapacity")
}

impl<'a> Vm<'a> {
    pub fn new(name: &'a str, t: &'a Target, state: &'a State) -> Result<Vm<'a>> {
        Self::before(name, t, state, None)
    }

    fn before(name: &'a str, t: &'a Target, state: &'a State, deadline: Option<Instant>) -> Result<Vm<'a>> {
        let need = |f: &Option<String>, what: &str| f.clone().with_context(|| format!("{name}: no {what}"));
        let key = t.key_source().fetch_before(deadline).context("the Oracle API key")?;
        let signer = Arc::new(Signer::new(
            &need(&t.tenancy, "tenancy")?,
            &need(&t.user, "user")?,
            &need(&t.fingerprint, "fingerprint")?,
            &key.value,
        )?);
        let base = t
            .api_url
            .clone()
            .unwrap_or_else(|| format!("https://iaas.{}.oraclecloud.com", t.region.as_deref().unwrap_or_default()));
        let path = format!("/20160918/instances/{}", need(&t.instance, "instance")?);
        Ok(Vm { name, t, state, api: Api::oracle(&base, Arc::clone(&signer)), signer, base, path, quiet: false })
    }

    fn say(&self, what: &str) {
        if !self.quiet {
            eprintln!("xt: {}: {what}", self.name);
        }
    }

    pub fn instance(&self) -> Result<Instance> {
        let (status, v) = self.api.call(Method::Get, &self.path, None)?;
        if status != 200 {
            let (code, message) = oracle_error(&v);
            bail!("Oracle answered {status} to reading {}: {code} {message}", self.name);
        }
        let num = |k: &str| v.pointer(&format!("/shapeConfig/{k}")).and_then(Value::as_f64).unwrap_or(0.0);
        Ok(Instance {
            state: v.get("lifecycleState").and_then(Value::as_str).unwrap_or("UNKNOWN").to_string(),
            ocpus: num("ocpus"),
            memory_gbs: num("memoryInGBs"),
            ad: v.get("availabilityDomain").and_then(Value::as_str).unwrap_or_default().to_string(),
        })
    }

    /// Wait until the instance is in `want`, or the wait or the run's deadline ends.
    fn wait_state(&self, want: &str, deadline: Option<Instant>) -> Result<Instance> {
        let end = Instant::now() + Duration::from_secs(WAIT_SECS);
        loop {
            let i = self.instance()?;
            if i.state == want {
                return Ok(i);
            }
            if Instant::now() >= end {
                bail!("{} is {} after {WAIT_SECS} s, not {want}", self.name, i.state);
            }
            proc::sleep(Duration::from_secs(3), deadline)?;
        }
    }

    /// Set a stopped instance's size, and wait until Oracle shows it.
    fn resize(&self, s: Shape, deadline: Option<Instant>) -> Result<()> {
        let body = json!({ "shapeConfig": { "ocpus": s.ocpus, "memoryInGBs": s.memory_gbs } });
        let (status, v) = self.api.call(Method::Put, &self.path, Some(&body))?;
        if !(200..300).contains(&status) {
            let (code, message) = oracle_error(&v);
            bail!("Oracle refused to resize {} to {} cores: {status} {code} {message}", self.name, s.ocpus);
        }
        let end = Instant::now() + Duration::from_secs(WAIT_SECS);
        while !self.instance()?.is(s) {
            if Instant::now() >= end {
                bail!("{} doesn't show {} cores {WAIT_SECS} s after the resize", self.name, s.ocpus);
            }
            proc::sleep(Duration::from_secs(3), deadline)?;
        }
        Ok(())
    }

    /// Ask for a start, trying again while Oracle says the instance is changing (409).
    fn start(&self, deadline: Option<Instant>) -> Result<Started> {
        let end = Instant::now() + Duration::from_secs(CONFLICT_SECS);
        loop {
            let (status, v) = self.api.call(Method::Post, &format!("{}?action=START", self.path), None)?;
            match status {
                200..=299 => return Ok(Started::Yes),
                409 if Instant::now() < end => proc::sleep(Duration::from_secs(5), deadline)?,
                _ => {
                    let (code, message) = oracle_error(&v);
                    return Ok(Started::Refused(status, code, message));
                }
            }
        }
    }

    /// Stop it through Oracle's API: a soft stop, the OS shut down first.
    pub fn softstop(&self) -> Result<()> {
        let (status, v) = self.api.call(Method::Post, &format!("{}?action=SOFTSTOP", self.path), None)?;
        if !(200..300).contains(&status) {
            let (code, message) = oracle_error(&v);
            bail!("Oracle refused to stop {}: {status} {code} {message}", self.name);
        }
        Ok(())
    }

    fn record_refusal(&self, run: &str, i: &Instance, s: Shape, status: u16, code: &str, message: &str) -> Result<()> {
        let line = json!({
            "run": run, "at": time::now_s(), "ad": i.ad, "ocpus": s.ocpus, "memory_gbs": s.memory_gbs,
            "status": status, "code": code, "message": message,
        });
        let path = self.state.root.join("machines").join(format!("{}-refusals.jsonl", self.name));
        let write = || -> std::io::Result<()> {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            f.write_all(format!("{line}\n").as_bytes())
        };
        write().context("couldn't record Oracle's refusal")
    }

    fn lock(&self) -> Result<crate::state::Lock> {
        self.state.lock(&format!("machines/{}.lock", self.name))
    }

    /// Close a session the machine has ended, and stop one running past its bound.
    /// What it found, for `xt usage` and `xt doctor`.
    pub fn settle(&self) -> Result<String> {
        let _l = self.lock()?;
        let i = self.instance()?;
        let now = time::now_s();
        let shape = format!("{} cores, {} GB", i.ocpus, i.memory_gbs);
        match (read_session(self.state, self.name), i.state.as_str()) {
            (Some(s), "STOPPED") => {
                let cost = close_session(self.state, self.name, self.t, &s, now)?;
                Ok(format!("STOPPED at {shape}; closed session {} at {:.4} {}", s.id, cost, self.currency()))
            }
            (Some(s), "RUNNING") if now > s.bound + ORPHAN_GRACE_SECS => {
                self.say("running past its session's bound: stopping it");
                self.softstop()?;
                self.wait_state("STOPPED", None)?;
                let cost = close_session(self.state, self.name, self.t, &s, time::now_s())?;
                Ok(format!("was RUNNING past its bound; stopped it, closed session {} at {cost:.4}", s.id))
            }
            (Some(s), state) => Ok(format!("{state} at {shape}, session {} open until {}", s.id, s.bound)),
            (None, state) => Ok(format!("{state} at {shape}")),
        }
    }

    fn currency(&self) -> &str {
        self.t.currency.as_deref().unwrap_or("")
    }

    fn remote(&self) -> Result<Remote> {
        Remote::new(self.t, self.state)
    }

    /// The machine's lease command: `<lease> <verb> <run> <seconds>`, its exit code.
    fn lease(
        &self,
        remote: &Remote,
        verb: &str,
        run: &str,
        secs: u64,
        deadline: Option<Instant>,
    ) -> Result<(i32, String)> {
        let mut words: Vec<String> =
            self.t.lease.as_deref().unwrap_or_default().split_whitespace().map(String::from).collect();
        words.extend([verb.to_string(), run.to_string(), secs.to_string()]);
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let until = Instant::now() + Duration::from_secs(15);
        let out = remote.capture(&words, None, Some(deadline.map_or(until, |d| d.min(until))), verb == "take")?;
        let code = out.status.code().unwrap_or(255);
        Ok((code, String::from_utf8_lossy(&out.stderr).trim().to_string()))
    }

    fn wait_ssh(&self, remote: &Remote, deadline: Option<Instant>) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(WAIT_SECS);
        loop {
            let limit = (Instant::now() + Duration::from_secs(20)).min(end);
            let tried = remote.capture(&["true"], None, Some(deadline.map_or(limit, |d| d.min(limit))), true);
            if tried.is_ok_and(|o| o.status.success()) {
                return Ok(());
            }
            if Instant::now() >= end {
                bail!("{} is RUNNING but ssh didn't answer for {WAIT_SECS} s", self.name);
            }
            proc::sleep(Duration::from_secs(3), deadline)?;
        }
    }

    /// The machine, started if it must be, held by this run's lease.
    fn acquire(&self, run: &str, limit: u64, floor: Option<f64>, deadline: Option<Instant>) -> Result<()> {
        let tail = limit + linger_secs(self.t) + STOP_SLACK_SECS;
        let mut i = {
            let _l = self.lock()?;
            let mut i = self.instance()?;
            if i.state == "STOPPING" {
                self.say("stopping; waiting for it to stop");
                i = self.wait_state("STOPPED", deadline)?;
            }
            if i.state == "STARTING" {
                i = self.wait_state("RUNNING", deadline)?;
            }
            if i.state == "RUNNING"
                && let Some(gb) = floor
                && !has_memory(i.memory_gbs, gb)
            {
                // Left as it is, its session too: smaller, it still does for other runs,
                // so the target isn't held.
                return Err(Unavailable(format!(
                    "{} is running with {} GB of memory, and this run needs {gb} GB",
                    self.name, i.memory_gbs
                ))
                .into());
            }
            let now = time::now_s();
            match (read_session(self.state, self.name), i.state.as_str()) {
                (Some(s), "STOPPED") => {
                    close_session(self.state, self.name, self.t, &s, now)?;
                }
                (Some(mut s), "RUNNING") => {
                    anyhow::ensure!(i.is(s.shape()), "Oracle instance size changed during the session");
                    s.holder = Some(run.into());
                    s.bound = s.bound.max(now + tail);
                    allowance::commit(self.state, self.name, self.t, &s)?;
                }
                (None, "RUNNING") => {
                    // Started outside xt: from now on it is counted.
                    self.say("found RUNNING with no session of xt's; counting it from now");
                    let s = Session {
                        id: run.into(),
                        started: now,
                        ocpus: i.ocpus,
                        memory_gbs: i.memory_gbs,
                        bound: now + tail,
                        holder: Some(run.into()),
                        may_have_run: true,
                    };
                    allowance::commit(self.state, self.name, self.t, &s)?;
                }
                (_, "STOPPED") => {}
                (_, other) => bail!("{} is {other}: it can't be started or used", self.name),
            }
            i
        };
        let remote = self.remote()?;
        if i.state == "RUNNING" {
            match self.take(&remote, run, deadline) {
                Ok(()) => match self.unfit(&remote, limit, deadline) {
                    None => return Ok(()),
                    Some(why) => {
                        // Its lease is this run's now, so nothing else takes it meanwhile.
                        self.say(&format!("{why}: restarting it for this run"));
                        i = self.restart(deadline)?;
                    }
                },
                Err(e) if e.downcast_ref::<Unavailable>().is_some() => return Err(e),
                Err(e) => {
                    // The watchdog may have stopped it just now: if so, start it again.
                    let now = self.instance()?;
                    if !matches!(now.state.as_str(), "STOPPING" | "STOPPED") {
                        return Err(e);
                    }
                    self.say("stopped as this run came; starting it again");
                    let _l = self.lock()?;
                    i = self.wait_state("STOPPED", deadline)?;
                    if let Some(s) = read_session(self.state, self.name) {
                        close_session(self.state, self.name, self.t, &s, time::now_s())?;
                    }
                }
            }
        }
        self.cold_start(run, limit, floor, &i, deadline)?;
        let up = (|| -> Result<()> {
            self.wait_state("RUNNING", deadline)?;
            self.wait_ssh(&remote, deadline)?;
            self.take(&remote, run, deadline)
        })();
        if let Err(e) = up {
            // Started for this run and not usable: stop it now rather than at its grace,
            // and count it only until it stops (Oracle's soft stop took 11 s).
            self.say(&format!("couldn't use it ({e:#}); stopping it"));
            if self.api.uninterrupted(|| self.softstop()).is_ok()
                && let Ok(_l) = self.lock()
                && let Some(mut s) = read_session(self.state, self.name)
            {
                s.bound = s.bound.min(time::now_s() + STOP_SLACK_SECS);
                let _ = write_session(self.state, self.name, &s);
            }
            return Err(e);
        }
        Ok(())
    }

    /// Start a stopped instance: each size with the run's memory in order, resized only
    /// if it must be.
    fn cold_start(
        &self,
        run: &str,
        limit: u64,
        floor: Option<f64>,
        i: &Instance,
        deadline: Option<Instant>,
    ) -> Result<()> {
        let (shapes, smaller): (Vec<Shape>, Vec<Shape>) =
            self.t.shapes.iter().copied().partition(|s| floor.is_none_or(|gb| has_memory(s.memory_gbs, gb)));
        if shapes.is_empty() {
            bail!("{} has no size with {} GB of memory", self.name, floor.unwrap_or_default());
        }
        let mut i = i.clone();
        use crate::connector::{Attempt, Selection, try_offers};
        let selection = try_offers(&shapes, deadline, |s| {
            if !i.is(*s) {
                self.say(&format!("setting it to {} cores and {} GB", s.ocpus, s.memory_gbs));
                self.resize(*s, deadline)?;
                i = self.instance()?;
            }
            anyhow::ensure!(i.is(*s) && i.state == "STOPPED", "Oracle instance changed before start");
            let now = time::now_s();
            let mut session = Session {
                id: run.into(),
                started: now,
                ocpus: s.ocpus,
                memory_gbs: s.memory_gbs,
                bound: now + START_SECS + limit + linger_secs(self.t) + STOP_SLACK_SECS,
                holder: Some(run.into()),
                may_have_run: true,
            };
            let _guard = self.lock()?;
            allowance::commit(self.state, self.name, self.t, &session)?;
            match self.start(deadline)? {
                Started::Yes => {
                    self.say(&format!("starting at {} cores", s.ocpus));
                    Ok(Attempt::Acquired(()))
                }
                Started::Refused(status, code, message) => {
                    self.record_refusal(run, &i, *s, status, &code, &message)?;
                    // Oracle's refusal is evidence that nothing ran.
                    session.may_have_run = false;
                    close_session(self.state, self.name, self.t, &session, time::now_s())?;
                    if !is_capacity(status, &code, &message) {
                        bail!("Oracle refused to start {}: {status} {code} {message}", self.name);
                    }
                    self.say(&format!("Oracle has no room for {} cores: {message}", s.ocpus));
                    Ok(Attempt::NoCapacity(format!("{} cores", s.ocpus)))
                }
            }
        })?;
        let Selection::Exhausted(refused) = selection else { return Ok(()) };
        if !smaller.is_empty() {
            // Not tried at the smaller sizes, which may have room for other runs: not held.
            return Err(Unavailable(format!(
                "{}: Oracle has no room for it at a size with {} GB ({})",
                self.name,
                floor.unwrap_or_default(),
                refused.join(", ")
            ))
            .into());
        }
        let why = format!("Oracle has no room for it at any size ({})", refused.join(", "));
        self.state.hold_for(self.name, UNAVAILABLE_HOLD_SECS, &why)?;
        Err(Unavailable(format!(
            "{}: {why}; held for {} so runs go elsewhere",
            self.name,
            duration::format(UNAVAILABLE_HOLD_SECS)
        ))
        .into())
    }

    /// Why the machine, running, won't do for a run that may hold it `limit` s, if it
    /// won't: its watchdog would stop it before the run could end.
    fn unfit(&self, remote: &Remote, limit: u64, deadline: Option<Instant>) -> Option<String> {
        let max = uptime_max_secs(self.t)?;
        match self.uptime(remote, deadline) {
            Some(up) if up + limit + STOP_SLACK_SECS > max => Some(format!(
                "up {}, and this run may hold it {}: its watchdog stops it at {}",
                duration::format(up),
                duration::format(limit),
                duration::format(max)
            )),
            Some(_) => None,
            None => {
                self.say("couldn't read how long it has been up; using it as it is");
                None
            }
        }
    }

    /// How long the machine has been up, by its own clock.
    fn uptime(&self, remote: &Remote, deadline: Option<Instant>) -> Option<u64> {
        let limit = Instant::now() + Duration::from_secs(30);
        let out = remote
            .capture(&["cat", "/proc/uptime"], None, Some(deadline.map_or(limit, |d| d.min(limit))), true)
            .ok()
            .filter(|o| o.status.success())?;
        let secs: f64 = String::from_utf8_lossy(&out.stdout).split_whitespace().next()?.parse().ok()?;
        (secs.is_finite() && secs >= 0.0).then_some(secs as u64)
    }

    /// Stop it for a fresh start. The run asking holds its lease, so nothing else takes
    /// it meanwhile; its session closes once it is down.
    fn restart(&self, deadline: Option<Instant>) -> Result<Instance> {
        let _l = self.lock()?;
        self.softstop()?;
        let i = self.wait_state("STOPPED", deadline)?;
        if let Some(s) = read_session(self.state, self.name) {
            close_session(self.state, self.name, self.t, &s, time::now_s())?;
        }
        Ok(i)
    }

    fn take(&self, remote: &Remote, run: &str, deadline: Option<Instant>) -> Result<()> {
        let (code, err) = self.lease(remote, "take", run, ttl_secs(self.t), deadline)?;
        match code {
            0 => Ok(()),
            3 => {
                // Held as when Oracle has no room, so a caller handing out slots goes
                // elsewhere instead of asking again at once.
                let why = format!("held by something xt didn't start ({err})");
                self.state.hold_for(self.name, UNAVAILABLE_HOLD_SECS, &why)?;
                let held = duration::format(UNAVAILABLE_HOLD_SECS);
                Err(Unavailable(format!("{}: {why}; held for {held} so runs go elsewhere", self.name)).into())
            }
            _ => bail!("{}: couldn't take its lease (exit {code}: {err})", self.name),
        }
    }

    /// Let it go: it stays up for the linger, then its watchdog stops it.
    fn release(&self, remote: &Remote, run: &str) {
        let linger = linger_secs(self.t);
        match self.lease(remote, "release", run, linger, None) {
            Ok((0, _)) => {
                if let Ok(_l) = self.lock()
                    && let Some(mut s) = read_session(self.state, self.name)
                {
                    s.bound = time::now_s() + linger + STOP_SLACK_SECS;
                    let _ = write_session(self.state, self.name, &s);
                }
            }
            // The lease lapses by itself, and the session's bound already covers that.
            Ok((code, err)) => eprintln!("xt: {}: couldn't release its lease (exit {code}: {err})", self.name),
            Err(e) => eprintln!("xt: {}: couldn't release its lease: {e:#}", self.name),
        }
    }
}

/// Renews the lease every minute while the run goes on. If the machine can't be
/// reached for longer than the lease lasts, it stops it through the API: xt's own
/// backstop beside the machine's watchdog.
struct Heartbeat {
    stop: Arc<AtomicBool>,
    lost: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Heartbeat {
    fn start(vm: &Vm, run: &str) -> Result<Heartbeat> {
        let stop = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(AtomicBool::new(false));
        let (stop2, lost2) = (Arc::clone(&stop), Arc::clone(&lost));
        let remote = vm.remote()?;
        let api = Api::oracle(&vm.base, Arc::clone(&vm.signer));
        let lease: Vec<String> =
            vm.t.lease.as_deref().unwrap_or_default().split_whitespace().map(String::from).collect();
        let (name, path, run, ttl) = (vm.name.to_string(), vm.path.clone(), run.to_string(), ttl_secs(vm.t));
        let every = Duration::from_secs((ttl / 3).clamp(1, 60));
        let handle = std::thread::spawn(move || {
            let mut last_ok = Instant::now();
            let mut capped = false;
            loop {
                let next = Instant::now() + every;
                while Instant::now() < next {
                    if stop2.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let mut words: Vec<&str> = lease.iter().map(String::as_str).collect();
                let secs = ttl.to_string();
                words.extend(["renew", run.as_str(), secs.as_str()]);
                match remote.capture(&words, None, Some(Instant::now() + Duration::from_secs(30)), false) {
                    Ok(o) if o.status.success() => last_ok = Instant::now(),
                    Ok(o) if o.status.code() == Some(4) && !capped => {
                        capped = true;
                        eprintln!("xt: {name}: this run has held it as long as one run may; its watchdog stops it now");
                    }
                    _ => {}
                }
                if last_ok.elapsed() > Duration::from_secs(ttl) {
                    eprintln!("xt: {name}: unreachable for longer than its lease; stopping it through Oracle's API");
                    api.for_cleanup();
                    let stopped = api.call(Method::Post, &format!("{path}?action=SOFTSTOP"), None);
                    if !matches!(stopped, Ok((200..=299, _))) {
                        eprintln!("xt: {name}: the stop failed; its watchdog stops it when the lease lapses");
                    }
                    lost2.store(true, Ordering::SeqCst);
                    return;
                }
            }
        });
        Ok(Heartbeat { stop, lost, handle: Some(handle) })
    }

    /// Stop renewing. True if the machine was lost and stopped.
    fn end(mut self) -> bool {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.lost.load(Ordering::SeqCst)
    }
}

pub struct Lease<'a> {
    vm: Vm<'a>,
    beat: Heartbeat,
}

pub fn acquire<'a>(job: &Job<'a>) -> Result<Lease<'a>> {
    let mut vm = Vm::before(job.target_name, job.target, job.state, job.deadline)?;
    vm.quiet = job.quiet;
    vm.api.set_deadline(job.deadline);
    let limit = run_limit(job.target, job.timeout_secs);
    vm.acquire(job.id, limit, job.min_memory_gbs, job.deadline)?;
    let beat = Heartbeat::start(&vm, job.id)?;
    Ok(Lease { vm, beat })
}

impl crate::connector::Lease for Lease<'_> {
    fn release(self: Box<Self>, job: &Job) -> Result<()> {
        let Self { vm, beat } = *self;
        let lost = beat.end();
        vm.api.for_cleanup();
        if lost {
            use crate::state::ssh::{Execution, Phase};
            // Once power is off the SSH endpoint can't issue a receipt. The
            // provider's confirmation proves the command can no longer run.
            let _lock = vm.lock()?;
            vm.wait_state("STOPPED", None).context("lost the machine and couldn't confirm it stopped")?;
            if let Some(s) = read_session(vm.state, vm.name) {
                close_session(vm.state, vm.name, vm.t, &s, time::now_s())?;
            }
            if let Some(record) = Execution::load(job.state, job.id, job.target)?
                && matches!(record.phase, Phase::Intended | Phase::Unresolved)
            {
                Execution::transition(job.state, job.id, job.target, Phase::Discharged)?;
            }
            bail!("lost {} during the run; xt stopped it", vm.name);
        }
        match vm.remote() {
            Ok(remote) => vm.release(&remote, job.id),
            Err(e) => eprintln!("xt: {}: {e:#}", vm.name),
        }
        Ok(())
    }
}

/// For `xt usage` and `xt doctor`: what each oracle target is doing, with stale
/// sessions closed and orphans stopped.
pub fn settle_all(cfg: &Config, state: &State) -> Vec<(String, Result<String>)> {
    cfg.targets
        .iter()
        .filter(|(_, t)| t.kind == Kind::Oracle)
        .map(|(name, t)| (name.clone(), Vm::new(name, t, state).and_then(|vm| vm.settle())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        let text = r#"
[targets.vm]
kind = "oracle"
instance = "ocid1.instance.x"
region = "eu-frankfurt-1"
tenancy = "t"
user = "u"
fingerprint = "f"
shapes = [{ ocpus = 16, memory_gbs = 32 }, { ocpus = 8, memory_gbs = 16 }]
core_hour = 0.007987
gb_hour = 0.00119805
budget = 38.0
currency = "GBP"
lease = "sudo -n /usr/local/sbin/ci-lease"
host = "ci@vm"
work_dir = "/home/ci/xt"
"#;
        crate::config::Config::parse(text).unwrap().targets.remove("vm").unwrap()
    }

    #[test]
    fn a_session_costs_its_time_at_its_size_and_list_price() {
        let t = target();
        let s = Session {
            id: "r".into(),
            started: 1000,
            ocpus: 16.0,
            memory_gbs: 32.0,
            bound: 4600,
            holder: None,
            may_have_run: true,
        };
        // An hour at 16 cores and 32 GB: 16 x 0.007987 + 32 x 0.00119805.
        assert!((s.cost_to(&t, 4600) - 0.1661).abs() < 0.0001, "{}", s.cost_to(&t, 4600));
        let half = Session { ocpus: 8.0, memory_gbs: 16.0, ..s.clone() };
        assert!((half.cost_to(&t, 4600) - 0.08306).abs() < 0.0001);
        assert!((t.rate() * 60.0 - 0.1661).abs() < 0.0001, "the rate is the largest size's");
    }

    #[test]
    fn a_run_bills_its_limit_plus_the_start_linger_and_stop() {
        let t = target();
        assert_eq!(overhead_secs(&t), 180 + 600 + 90);
        assert_eq!(run_limit(&t, None), 4 * 3600);
        assert_eq!(run_limit(&t, Some(600)), 600);
        assert_eq!(run_limit(&t, Some(9 * 3600)), 4 * 3600, "never past one holder's cap");
        assert_eq!(crate::kind::max_job_secs(&t), Some(4 * 3600 + 870));
    }

    #[test]
    fn capacity_is_oracles_out_of_host_capacity() {
        assert!(is_capacity(500, "InternalError", "Out of host capacity."));
        assert!(!is_capacity(400, "LimitExceeded", "over the quota for capacity"), "a 4xx is ours to fix");
        assert!(!is_capacity(500, "InternalError", "something else"));
    }
}
