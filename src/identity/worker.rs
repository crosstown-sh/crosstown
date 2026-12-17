//! Authorisation for a native worker over SSH or a pinned direct connection.
//! Roster exchange has a separate pinned channel. Queue tickets never update membership.
use super::{Authority, Signer, hex, key, verify};
use crate::{config, state::State};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Trust {
    state_dir: PathBuf,
    target: String,
    #[serde(default)]
    pub(crate) allow_agents: bool,
}

impl Trust {
    pub(crate) fn endpoint(&self) -> Result<(State, &str)> {
        ensure!(self.state_dir.is_absolute() && config::valid_name(&self.target), "invalid worker trust policy");
        Ok((State { root: self.state_dir.clone() }, &self.target))
    }

    pub fn open(&self) -> Result<Worker> {
        let authority = Authority::open(&self.endpoint()?.0)?;
        let (p, r) = authority.current.as_ref().context("worker needs an enrolled identity")?;
        ensure!(r.devices.contains(&p.device), "worker device revoked");
        Ok(Worker { authority, target: self.target.clone(), allow_agents: self.allow_agents })
    }
}

pub(crate) struct Worker {
    authority: Authority,
    target: String,
    allow_agents: bool,
}

/// The public identity and grant the worker accepted. A grant change
/// invalidates outstanding work even if the public key is reused.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub(crate) signer: String,
    scope: String,
    revision: u64,
}

pub(crate) fn challenge() -> Result<String> {
    Ok(hex(&key::random()?[..16]))
}

fn digest(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

pub(super) fn binding(auth: &Authority, signer: &str, worker: &str, target: &str) -> Result<Binding> {
    let (p, r) = auth.current.as_ref().context("signed worker requires device enrolment")?;
    ensure!(r.devices.iter().any(|d| d == worker), "worker device missing from roster");
    let grant = auth.grant(signer);
    ensure!(grant.is_some() || r.devices.iter().any(|d| d == signer), "worker caller missing, revoked or expired");
    if let Some(g) = grant {
        ensure!(g.allows(target), "worker target outside agent grant");
    }
    let scope = digest(&serde_json::to_vec(&(&p.admin, worker, target, signer, grant))?);
    Ok(Binding { signer: signer.into(), scope, revision: r.revision })
}

impl Worker {
    pub fn revision(&self) -> Result<String> {
        let (_, roster) = self.authority.current.as_ref().context("missing worker roster")?;
        Ok(roster.revision.to_string())
    }

    pub fn authorize(&self, signer: &str, agent: bool) -> Result<Binding> {
        let (pin, roster) = self.authority.current.as_ref().context("missing worker pin")?;
        let b = binding(&self.authority, signer, &pin.device, &self.target)?;
        if !roster.devices.iter().any(|d| d == signer) {
            ensure!(self.allow_agents, "worker does not accept agent keys");
            ensure!(agent, "agent cannot claim human priority");
        }
        Ok(b)
    }
    pub(crate) fn authorize_wake(&self, signer: &str, target: &str) -> Result<Binding> {
        let binding = self.authorize(signer, true)?;
        if let Some(grant) = self.authority.grant(signer) {
            ensure!(grant.allows(target), "wake target outside agent grant");
        }
        Ok(binding)
    }
    pub(crate) fn member(&self, key: &str) -> bool {
        self.authority.current.as_ref().is_some_and(|(_, r)| r.devices.iter().any(|k| k == key))
    }

    pub fn recheck(&self, old: &Binding) -> Result<()> {
        let b = self.authorize(&old.signer, true)?;
        ensure!(old.scope == b.scope && old.revision <= b.revision, "worker authority changed");
        Ok(())
    }
}

impl Binding {
    pub(super) fn message(&self, work: &Path, operation: &impl Serialize) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&("crosstown/worker/v1", &self.scope, work, operation))?)
    }
    pub(crate) fn verify(&self, work: &Path, operation: &impl Serialize, signature: &str) -> Result<()> {
        verify(&self.signer, &self.message(work, operation)?, signature)
    }
}

pub(crate) fn sign(
    state: &State,
    worker: &str,
    target: &str,
    work: &Path,
    operation: &impl Serialize,
) -> Result<(String, String)> {
    let auth = Authority::open(state)?;
    let (pin, roster) = auth.current.as_ref().context("signed worker requires device enrolment")?;
    ensure!(roster.devices.contains(&pin.device), "caller device revoked");
    // A detached agent session has no signing key. Never use the
    // owner's device key to elevate its delegated session.
    ensure!(
        super::agent::current(state)?.is_none() || super::agent::signing_key()?.is_some(),
        "signed worker needs the original agent key"
    );
    let signer = Signer::local(&state.root, true)?;
    let id = key::public(&signer.key);
    let b = binding(&auth, &id, worker, target)?;
    Ok((id, hex(signer.key.sign(&b.message(work, operation)?).as_ref())))
}

pub(crate) fn command(operation: &str, workspace: &str, slot: u32, id: &str, body: &[u8]) -> serde_json::Value {
    command_digest(operation, workspace, slot, id, &digest(body))
}

fn command_digest(operation: &str, workspace: &str, slot: u32, id: &str, hash: &str) -> serde_json::Value {
    serde_json::json!([operation, workspace, slot, id, hash])
}

// The detached session owner has the author's one-command delegation but
// never receives XT_KEY. Its parent signs exactly one terminal frame on
// the private startup pipes before returning control to the user.
pub(crate) fn session_signature(body: &[u8]) -> Result<String> {
    use std::io::{Read, Write};
    let mut out = std::io::stdout().lock();
    out.write_all(digest(body).as_bytes())?;
    out.flush()?;
    let mut signature = String::new();
    std::io::stdin().lock().take(129).read_to_string(&mut signature)?;
    super::decode::<64>(&signature)?;
    Ok(signature)
}

pub(crate) fn approve_terminal(
    state: &State,
    target: &config::Target,
    lease: &crate::lease::Lease,
    id: &str,
    hash: &str,
) -> Result<String> {
    super::decode::<32>(hash)?;
    let op = command_digest("terminal", &lease.workspace, lease.slot, id, hash);
    let device = target.worker_device.as_deref().context("missing worker device")?;
    let work = target.work_dir.as_deref().context("missing worker directory")?;
    let (signer, sig) = sign(state, device, &lease.target, Path::new(work), &op)?;
    ensure!(lease.principal.as_ref().is_some_and(|p| p.key == signer), "wrong terminal owner");
    Ok(sig)
}
