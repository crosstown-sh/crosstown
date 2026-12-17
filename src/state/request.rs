//! A loopback submission is owned by a separate xt process. The request ID
//! survives disconnected clients and console restarts. Never recreate a
//! command from a receipt, even if its owner died before allocating a slot.
use super::State;
use crate::{config, identity::hex, time};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::OnceLock,
};

static CURRENT: OnceLock<PathBuf> = OnceLock::new();

pub fn valid(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn fingerprint(args: &[String]) -> Result<String> {
    let cwd = std::env::current_dir()?;
    let config = config::config_path();
    let bytes = serde_json::to_vec(&(cwd.as_os_str().as_bytes(), config.as_os_str().as_bytes(), args))?;
    Ok(hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref()))
}

#[derive(Serialize, Deserialize)]
struct Claim {
    operation: String,
    fingerprint: String,
    started: u64,
    lease: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Outcome {
    ended: u64,
    exit: i32,
    error: Option<String>,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(file.metadata()?.is_file(), "invalid request state");
    Ok(Some(serde_json::from_reader(file.take(16384))?))
}

fn publish(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec(value)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dir.join(name))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn directory(state: &State, id: &str, create: bool) -> Result<Option<PathBuf>> {
    ensure!(valid(id), "invalid request id");
    let mut dir = state.root.clone();
    for name in ["requests", id] {
        dir.push(name);
        if create {
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => File::open(dir.parent().context("missing parent")?)?.sync_all()?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        match fs::symlink_metadata(&dir) {
            Ok(meta) => ensure!(meta.is_dir(), "invalid request directory"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !create => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(dir))
}

fn owner(id: &str) -> String {
    format!("requests/{id}/owner")
}

/// This is the single point at which work is admitted. Even concurrent
/// processes with the same key can only publish one immutable claim.
pub fn execute(state: &State, id: &str, args: &[String], work: impl FnOnce() -> Result<i32>) -> Result<i32> {
    let dir = directory(state, id, true)?.context("no request directory")?;
    let Some(_lock) = state.try_lock(&owner(id))? else { return Ok(0) };
    if dir.join("claim").try_exists()? {
        return Ok(0);
    }
    let claim = Claim {
        operation: args[0].clone(),
        fingerprint: fingerprint(args)?,
        started: time::now_s(),
        lease: matches!(args[0].as_str(), "exec" | "release").then(|| args[1].clone()),
    };
    publish(&dir, "claim", &claim)?;
    ensure!(CURRENT.set(dir.clone()).is_ok(), "request already active");
    let result = work();
    let outcome = Outcome {
        ended: time::now_s(),
        exit: result.as_ref().copied().unwrap_or(crate::run::CANNOT_RUN),
        error: result.as_ref().err().map(|e| e.to_string().chars().take(1024).collect()),
    };
    publish(&dir, "outcome", &outcome)?;
    result
}

/// Publish the queue identity before any work can start. A shard group
/// owns the link for its children. Lease acquisition uses a lease ID.
pub fn link(value: &str) -> Result<()> {
    if let Some(dir) = CURRENT.get() {
        publish(dir, "link", &value)?;
    }
    Ok(())
}

/// Only the holder of this request's original claim may append a retry.
/// Preserve the first link so a restart cannot turn this into fresh work.
pub fn link_retry(parent: &str, id: &str) -> Result<()> {
    if let Some(dir) = CURRENT.get() {
        ensure!(read::<String>(&dir.join("link"))?.as_deref() == Some(parent), "original request changed");
        publish(dir, "retry", &id)?;
    }
    Ok(())
}

pub fn cancelled() -> bool {
    CURRENT.get().is_some_and(|dir| dir.join("cancel").exists())
}

pub struct Receipt {
    pub fingerprint: String,
    pub body: Value,
}

pub fn lookup(state: &State, id: &str) -> Result<Option<Receipt>> {
    let Some(dir) = directory(state, id, false)? else { return Ok(None) };
    let Some(claim) = read::<Claim>(&dir.join("claim"))? else { return Ok(None) };
    // Check ownership first so the worker cannot finish between reading
    // the result and testing its lock, falsely signalling a lost result.
    let owner_gone = state.try_lock(&owner(id))?.is_some();
    let outcome = read::<Outcome>(&dir.join("outcome"))?;
    let link = read::<String>(&dir.join("link"))?;
    let retry = read::<String>(&dir.join("retry"))?;
    let (run, lease) = match claim.operation.as_str() {
        "lease" | "session" => (None, link),
        _ => (link, claim.lease),
    };
    let phase = if outcome.is_some() {
        "finished"
    } else if owner_gone {
        "unknown"
    } else {
        "running"
    };
    let body = json!({"version":1,"id":id,"operation":claim.operation,"state":phase,
        "started":claim.started,"ended":outcome.as_ref().map(|o|o.ended),
        "exit":outcome.as_ref().map(|o|o.exit),"error":outcome.and_then(|o|o.error),
        "retry_of":retry.as_ref().and(run.as_ref()),"run":retry.as_ref().or(run.as_ref()),"lease":lease,"cancellation_requested":dir.join("cancel").try_exists()?});
    Ok(Some(Receipt { fingerprint: claim.fingerprint, body }))
}

pub fn cancel(state: &State, id: &str) -> Result<()> {
    let dir = directory(state, id, false)?.context("unknown request")?;
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(dir.join("cancel"))?;
    Ok(())
}
