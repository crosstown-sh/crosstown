//! The helper version and destination belong to the run. A client upgraded
//! during execution must still use the original helper for recovery.
use std::{fs, io};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::{State, write_atomic};
use crate::config::Target;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Prepared,
    Intended,
    Unresolved,
    Discharged,
}

// The peer helper observes the authenticated launch socket. Record it
// independently of metadata transitions owned by the parent. Follow-up
// status, cancellation and file sockets never overwrite this observation.
#[derive(Serialize, Deserialize)]
pub(crate) struct LaunchRoute {
    pub target: String,
    pub slot: u32,
    pub index: usize,
    pub relay: bool,
    #[serde(default)]
    pub discovered: bool,
}

impl LaunchRoute {
    pub fn save(&self, state: &State, run: &str) -> Result<()> {
        let m = state.read_meta(run)?;
        ensure!(
            m.is_live() && m.target.as_ref() == Some(&self.target) && m.slot == Some(self.slot),
            "launch no longer matches the local run"
        );
        write_atomic(&state.run_dir(run).join("peer-route.json"), &serde_json::to_vec(self)?)?;
        Ok(())
    }

    pub(super) fn load(state: &State, run: &str) -> Option<Self> {
        let bytes = fs::read(state.run_dir(run).join("peer-route.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

#[derive(Serialize, Deserialize)]
pub struct Execution {
    pub helper: String,
    #[serde(default)]
    pub native: bool,
    destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_device: Option<String>,
    pub phase: Phase,
}

pub(crate) fn destination(t: &Target) -> Result<String> {
    let bytes = serde_json::to_vec(&(&t.kind.name(), &t.host, t.port, &t.work_dir, &t.instance, &t.region))?;
    let bytes =
        if let Some(routes) = &t.fallbacks { serde_json::to_vec(&(bytes, "fallbacks", routes))? } else { bytes };
    // Preserve pre-enrolment recovery records. A signed destination must
    // never be silently replaced by an unsigned one during an active lease.
    let bytes = if let Some(device) = &t.worker_device { serde_json::to_vec(&(bytes, device))? } else { bytes };
    let bytes = if t.worker_vm() { serde_json::to_vec(&(bytes, "offline-vm", &t.image, &t.arch))? } else { bytes };
    let bytes = if t.worker_container() { serde_json::to_vec(&(bytes, "offline", &t.image, &t.arch))? } else { bytes };
    let bytes = if let Some(manifest) = &t.image_manifest {
        serde_json::to_vec(&(bytes, manifest, &t.image, &t.container))?
    } else {
        bytes
    };
    let bytes = if let Some(vm) = &t.vm { serde_json::to_vec(&(bytes, vm, &t.image))? } else { bytes };
    let bytes = if t.toolchains { serde_json::to_vec(&(bytes, "managed-toolchains"))? } else { bytes };
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    Ok(digest.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

fn path(state: &State, id: &str, t: &Target) -> std::path::PathBuf {
    // Metered machines have a separate provider reservation and receipt.
    state.run_dir(id).join(if t.connector().metered_machine() { "worker.json" } else { "remote.json" })
}

impl Execution {
    pub fn prepare(state: &State, id: &str, t: &Target, helper: String) -> Result<()> {
        let path = path(state, id, t);
        ensure!(!path.try_exists()?, "run {id} already has a remote record");
        let record = Self {
            helper,
            native: false,
            destination: destination(t)?,
            phase: Phase::Prepared,
            worker_device: t.worker_device.clone(),
        };
        write_atomic(&path, &serde_json::to_vec(&record)?)?;
        Ok(())
    }

    pub fn load(state: &State, id: &str, t: &Target) -> Result<Option<Self>> {
        let bytes = match fs::read(path(state, id, t)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let record: Self = serde_json::from_slice(&bytes)?;
        ensure!(record.destination == destination(t)?, "worker destination has changed since run {id}");
        ensure!(
            record.helper.len() == 64 && record.helper.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid worker helper hash"
        );
        Ok(Some(record))
    }

    pub fn intend(state: &State, id: &str, t: &Target, helper: String, native: bool) -> Result<()> {
        let mut record = Self::load(state, id, t)?.ok_or_else(|| anyhow::anyhow!("missing worker record"))?;
        ensure!(record.phase == Phase::Prepared, "run {id} already started");
        record.helper = helper;
        record.native = native;
        record.phase = Phase::Intended;
        write_atomic(&path(state, id, t), &serde_json::to_vec(&record)?)?;
        Ok(())
    }

    pub fn transition(state: &State, id: &str, t: &Target, next: Phase) -> Result<()> {
        use Phase::*;
        let mut record = Self::load(state, id, t)?.ok_or_else(|| anyhow::anyhow!("missing worker record"))?;
        ensure!(
            matches!(
                (&record.phase, &next),
                (Prepared, Discharged) | (Intended, Discharged | Unresolved) | (Unresolved, Discharged)
            ),
            "invalid worker transition for run {id}"
        );
        record.phase = next;
        write_atomic(&path(state, id, t), &serde_json::to_vec(&record)?)?;
        Ok(())
    }
}
