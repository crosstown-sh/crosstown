//! Local memory pressure. A supervisor can affect only its own unreaped
//! child group. The shared lock limits a pressure event to one paused build.
use std::{
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    capacity::{self, Pressure, Reading},
    classify::Class,
    state::{Lock, RunMeta, RunState, State, local, write_atomic},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Level {
    Normal,
    Warning,
    Critical,
}

pub fn level(r: &Reading) -> Level {
    match r.memory_pressure {
        Some(Pressure::MacosLevel(4)) => Level::Critical,
        Some(Pressure::MacosLevel(2)) => Level::Warning,
        // PSI is a percentage of time spent stalled. Require both sustained
        // stalls and little available memory before stopping work on Linux.
        Some(Pressure::LinuxSomeAvg10(avg))
            if avg >= 25.0
                && r.free_memory_bytes.zip(r.total_memory_bytes).is_some_and(|(free, total)| free < total / 20) =>
        {
            Level::Critical
        }
        Some(Pressure::LinuxSomeAvg10(avg)) if avg >= 10.0 => Level::Warning,
        _ => Level::Normal,
    }
}

pub fn parallelism(tool: &Path, class: Class, warning: bool) -> Option<&'static str> {
    if !warning || class == Class::Pass {
        return None;
    }
    let key = match tool.file_name()?.to_str()? {
        "cargo" => "CARGO_BUILD_JOBS",
        "go" => "GOMAXPROCS",
        _ => return None,
    };
    std::env::var_os(key).is_none().then_some(key)
}

fn eligible(m: &RunMeta) -> bool {
    m.state == RunState::Running && m.demand.class == Class::Build && m.demand.agent.is_some()
}

fn newest(state: &State, id: &str) -> bool {
    let Ok(runs) = state.runs() else {
        return false;
    };
    runs.into_iter()
        .filter(|m| {
            eligible(m)
                && state.owner_alive(&m.id)
                && matches!(local::load(&state.run_dir(&m.id)), Ok(local::Process::Active { .. }))
        })
        .max_by_key(|m| (m.started_us, m.id.clone()))
        .is_some_and(|m| m.id == id)
}

pub struct Monitor<'a> {
    state: &'a State,
    id: &'a str,
    next: Instant,
    paused: Option<Lock>,
}

impl<'a> Monitor<'a> {
    pub fn new(state: &'a State, m: &'a RunMeta) -> Option<Self> {
        eligible(m).then_some(Self { state, id: &m.id, next: Instant::now(), paused: None })
    }

    /// Called by the only thread allowed to reap this child, between
    /// non-blocking waits. A concurrent exit still pins the process ID.
    pub fn poll(&mut self, child: &std::process::Child) {
        if Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + Duration::from_secs(2);
        let pressure = capacity::read(&self.state.root, vec![]).map(|r| level(&r)).unwrap_or(Level::Normal);
        self.update(child, pressure);
    }

    fn update(&mut self, child: &std::process::Child, pressure: Level) {
        if pressure != Level::Critical {
            self.resume(child);
        } else if self.paused.is_none()
            && let Ok(Some(lock)) = self.state.try_lock("pressure.lock")
            && newest(self.state, self.id)
        {
            // SAFETY: the supervisor owns the unreaped group leader.
            if unsafe { libc::killpg(child.id() as i32, libc::SIGSTOP) } == 0 {
                self.paused = Some(lock);
                self.record(true);
            }
        }
    }

    pub fn resume(&mut self, child: &std::process::Child) {
        if self.paused.is_some() {
            // SAFETY: the same supervisor still owns this unreaped child.
            if unsafe { libc::killpg(child.id() as i32, libc::SIGCONT) } == 0 {
                self.paused.take();
                self.record(false);
            }
        }
    }

    fn record(&self, paused: bool) {
        let data = serde_json::json!({"paused":paused,"at":crate::time::now_s(),"reason":"critical memory pressure"});
        let _ = write_atomic(&self.state.run_dir(self.id).join("pressure.json"), data.to_string().as_bytes());
    }
}

pub fn status(state: &State, id: &str) -> Option<serde_json::Value> {
    let data = std::fs::read(state.run_dir(id).join("pressure.json")).ok()?;
    serde_json::from_slice(&data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::process::CommandExt, process::Command};

    #[test]
    fn no_test_browser_check_or_human_job_is_ever_paused() {
        let mut m = RunMeta { state: RunState::Running, ..Default::default() };
        m.demand.class = Class::Build;
        assert!(!eligible(&m));
        m.demand.agent = Some("agent".into());
        assert!(eligible(&m));
        for class in [Class::Browser, Class::Check, Class::Test, Class::Pass] {
            m.demand.class = class;
            assert!(!eligible(&m));
        }
    }

    #[test]
    fn linux_needs_both_stalls_and_scarce_memory_to_stop_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = capacity::read(dir.path(), vec![]).unwrap();
        r.total_memory_bytes = Some(100);
        r.free_memory_bytes = Some(20);
        r.memory_pressure = Some(Pressure::LinuxSomeAvg10(35.0));
        assert_eq!(level(&r), Level::Warning);
        r.free_memory_bytes = Some(3);
        assert_eq!(level(&r), Level::Critical);
        r.memory_pressure = Some(Pressure::MacosLevel(2));
        assert_eq!(level(&r), Level::Warning);
        r.memory_pressure = None;
        assert_eq!(level(&r), Level::Normal);
    }

    #[test]
    fn the_newest_agent_build_pauses_and_resumes_its_own_child_group() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::at(dir.path().into()).unwrap();
        let mut child = Command::new("sleep").arg("15").process_group(0).spawn().unwrap();
        let build = |started| {
            let (id, owner) = state.reserve_run().unwrap();
            let mut m = RunMeta { id, ..Default::default() };
            m.demand.class = Class::Build;
            m.demand.agent = Some("agent".into());
            state.create_run(&m).unwrap();
            state
                .transition(&mut m, RunState::Running, |m| {
                    m.started_us = Some(started);
                    Ok(())
                })
                .unwrap();
            local::intend(&state, &m.id).unwrap();
            local::activate(&state.run_dir(&m.id), child.id()).unwrap();
            (m, owner)
        };
        let (older, _first) = build(10);
        let (newer, _second) = build(20);
        let mut first = Monitor::new(&state, &older).unwrap();
        let mut second = Monitor::new(&state, &newer).unwrap();
        first.update(&child, Level::Critical);
        assert!(first.paused.is_none());
        second.update(&child, Level::Critical);
        assert!(second.paused.is_some());
        assert_eq!(status(&state, &newer.id).unwrap()["paused"], true);
        let mut stopped = 0;
        // SAFETY: this test owns the child. WUNTRACED observes its stop without reaping.
        let pid = unsafe { libc::waitpid(child.id() as i32, &mut stopped, libc::WUNTRACED) };
        assert_eq!(pid, child.id() as i32);
        assert!(libc::WIFSTOPPED(stopped));
        second.update(&child, Level::Warning);
        assert!(second.paused.is_none());
        assert_eq!(status(&state, &newer.id).unwrap()["paused"], false);
        crate::proc::stop_group(&mut child, libc::SIGTERM);
        assert!(crate::process_group::gone(pid));
    }
}
