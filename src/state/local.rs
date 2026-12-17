//! A local run's obligation to clean up its process group.
use std::{
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::{State, write_atomic};

// The lock covers the supervisor's entire lifetime, including the gap between
// spawning bash and committing its group id. The recovery path never signals
// a group from a saved number. It only checks whether that group is gone.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "local", rename_all = "lowercase")]
pub(crate) enum Process {
    Intended,
    Active { pgid: u32 },
    Unresolved { pgid: u32 },
    Discharged,
}

fn save(dir: &Path, record: Process) -> Result<()> {
    write_atomic(&dir.join("remote.json"), &serde_json::to_vec(&record)?).context("can't record the local process")
}

pub(crate) fn load(dir: &Path) -> Result<Process> {
    let data = fs::read(dir.join("remote.json")).context("missing local process record")?;
    let record: serde_json::Value = serde_json::from_slice(&data)?;
    if record.get("local").is_none() {
        // Old versions stored only a pgid. It can already have been reused.
        let pgid = serde_json::from_value(record["pgid"].clone())?;
        return Ok(Process::Unresolved { pgid });
    }
    Ok(serde_json::from_value(record)?)
}

pub(crate) fn activate(dir: &Path, pgid: u32) -> Result<()> {
    ensure!(load(dir)? == Process::Intended, "run is not awaiting launch");
    save(dir, Process::Active { pgid })
}

fn group_gone(pgid: u32) -> Result<bool> {
    ensure!(pgid > 1 && pgid <= i32::MAX as u32, "invalid process group id");
    // SAFETY: signal zero only tests existence. EPERM is not proof of absence.
    Ok(unsafe { libc::killpg(pgid as i32, 0) } != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
}

/// Even after xt's slot lock drops, a known live local group still occupies
/// the slot. Other notes go through the full check before the next launch.
pub(super) fn occupied(state: &State, id: &str) -> bool {
    match load(&state.run_dir(id)) {
        Ok(Process::Active { pgid } | Process::Unresolved { pgid }) => matches!(group_gone(pgid), Ok(false)),
        _ => false,
    }
}

pub fn intend(state: &State, id: &str) -> Result<()> {
    let dir = state.run_dir(id);
    ensure!(!dir.join("remote.json").try_exists()?, "run {id} already has a process record");
    save(&dir, Process::Intended)
}

pub fn reconcile(state: &State, id: &str) -> Result<()> {
    let dir = state.run_dir(id);
    let end = Instant::now() + Duration::from_secs(15);
    let _guard = loop {
        if let Some(lock) = state.try_lock(&format!("runs/{id}/local.lock"))? {
            break lock;
        }
        ensure!(Instant::now() < end, "run {id}: supervisor is still cleaning up");
        std::thread::sleep(Duration::from_millis(50));
    };
    crate::cgroup::verify_idle(&dir.join("cgroup"))?;
    match load(&dir)? {
        Process::Discharged => return Ok(()),
        Process::Intended => {} // the wrapper was never given permission to start
        Process::Active { pgid } | Process::Unresolved { pgid } => {
            if !group_gone(pgid)? {
                save(&dir, Process::Unresolved { pgid })?;
                bail!("run {id}: can't confirm process group {pgid} ended, leaving the slot reserved");
            }
        }
    }
    let tools = dir.join("tools");
    if tools.try_exists()? {
        ensure!(fs::symlink_metadata(&tools)?.is_dir(), "invalid private tool directory");
        fs::remove_dir_all(tools)?;
    }
    for name in ["env", "setup-env"] {
        match fs::remove_file(dir.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    save(&dir, Process::Discharged)
}
