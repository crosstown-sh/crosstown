//! A final record is sealed once. Export reads the existing signature,
//! never a reconstruction from mutable logs, placement or ledger files.
use super::{agent, directory, hex, key, latest, pin, read, verify};
use crate::state::{RunMeta, State};
use anyhow::{Context, Result, ensure};
use ring::signature::Ed25519KeyPair;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const LIMIT: u64 = 12 << 20;
const DOMAIN: &str = "crosstown/run-record/v1";

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Device,
    Temporary,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    version: u8,
    mode: Mode,
    signer: String,
    record: Value,
    signature: String,
}

impl Signed {
    fn message(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(DOMAIN, self.version, self.mode, &self.signer, &self.record))?)
    }
    fn seal(key: &Ed25519KeyPair, mode: Mode, record: Value) -> Result<Self> {
        let mut s = Self { version: 1, mode, signer: key::public(key), record, signature: String::new() };
        s.signature = hex(key.sign(&s.message()?).as_ref());
        Ok(s)
    }
    fn id(&self) -> Result<&str> {
        let id = self.record["run"].as_str().context("missing run id")?;
        ensure!(
            !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
            "invalid run id"
        );
        Ok(id)
    }
    fn check(&self) -> Result<()> {
        ensure!(self.version == 1, "unsupported record version");
        self.id()?;
        verify(&self.signer, &self.message()?, &self.signature).context("invalid run signature")
    }
}

fn limited(path: &Path) -> Result<Vec<u8>> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    ensure!(file.metadata()?.is_file() && file.metadata()?.len() <= LIMIT, "invalid or oversized record");
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "record exceeds size limit");
    Ok(bytes)
}

fn optional(dir: &Path, name: &str) -> Result<Value> {
    let path = dir.join(name);
    match limited(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => Ok(Value::Null),
        Err(e) => Err(e),
    }
}

fn signing_key(state: &State) -> Result<(Mode, Ed25519KeyPair)> {
    let root = directory(state);
    if let Some(p) = pin(&root)?
        && root.join("record-key.json").try_exists()?
    {
        let device: String = read(&root.join("record-key.json"))?;
        ensure!(
            device == p.device && latest(&root, &p.admin)?.devices.contains(&device),
            "record signing device revoked or changed"
        );
        return Ok((Mode::Device, key::load(&device)?));
    }
    // No keychain identity in a local-only workspace. The public key
    // authenticates this one record only when pinned independently.
    Ok((Mode::Temporary, key::ephemeral()?))
}

pub fn save(state: &State, m: &RunMeta) -> Result<()> {
    ensure!(!m.is_live(), "cannot sign an unfinished run");
    let dir = state.run_dir(&m.id);
    let placement = optional(&dir, "placement.json")?;
    let mut remote = optional(&dir, "remote.json")?;
    if let Some(map) = remote.as_object_mut() {
        map.remove("branch");
        map.remove("destination");
        if m.container() {
            map.remove("claim");
        }
    }
    let mut results = optional(&dir, "results.json")?;
    if let Some(map) = results.as_object_mut() {
        // An exported artifact location is relative to the artifact root,
        // never a path into the original user's home directory.
        map.remove("artifact_root");
    }
    let usage = optional(&dir, "usage.json")?;
    let charge = optional(&dir, "charge.json")?;
    let data = json!({
        "warm_pool":m.warm_pool,"warm_parent":m.warm_parent,
        "retry_of":m.retry_of,"retry_preempted":m.retry_preempted,
        "run":m.id,"workspace":m.workspace,"directory":m.dir,"command":m.command,
        "commit":m.commit,"payload":m.tree,"dirty":m.dirty,"files":m.files,"no_source":m.no_source,
        "principal":m.demand.principal,"account":m.account,"agent":m.demand.agent.is_some(),
        "target":m.target,"slot":m.slot,"shard":m.shard,"lease":m.lease,"execution":m.execution,
        "placement":placement,"provider":remote,"usage":usage,
        "created_us":m.created_us,"started_us":m.started_us,"ended_us":m.ended_us,
        "startup_ms":m.startup.as_ref().map(|s|s.millis),
        "state":m.state,"exit":m.exit,"results":results["report"],"charge":charge,
    });
    let (mode, key) = signing_key(state)?;
    let signed = Signed::seal(&key, mode, data)?;
    let bytes = serde_json::to_vec(&signed)?;
    ensure!(bytes.len() as u64 <= LIMIT, "record exceeds size limit");
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dir.join("record.json"))?;
    Ok(())
}

fn load(path: &Path) -> Result<Signed> {
    let bytes = limited(path)?;
    let data = bytes.trim_ascii();
    let s: Signed = serde_json::from_slice(data)?;
    s.check()?;
    // Also reject duplicate JSON keys and noncanonical encodings that
    // another parser could interpret differently.
    ensure!(serde_json::to_vec(&s)? == data, "expected the original xt record encoding");
    Ok(s)
}

/// Read the sealed report for CLI comparisons and the console. Checking
/// its signature here does not imply that a remote user trusts its signer.
pub fn report(state: &State, id: &str) -> Result<Option<(Value, Value)>> {
    let path = state.run_dir(id).join("record.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let mut s = load(&path)?;
    ensure!(s.id()? == id, "record belongs to a different run");
    Ok(Some((s.record["results"].take(), json!({"mode":s.mode,"signer":s.signer}))))
}

pub fn record(state: &State, prefix: &str) -> Result<i32> {
    let m = state.find_run(prefix)?;
    agent::check_run(state, &m)?;
    ensure!(!m.is_live(), "run has not finished");
    let s = load(&state.run_dir(&m.id).join("record.json")).context("signed record unavailable")?;
    ensure!(s.id()? == m.id, "record belongs to a different run");
    println!("{}", serde_json::to_string(&s)?);
    Ok(0)
}

pub fn verify_file(state: &State, path: &Path, expected: Option<&str>, json: bool) -> Result<i32> {
    agent::current(state)?;
    let s = load(path)?;
    let id = s.id()?;
    let root = directory(state);
    let trust = if let Some(expected) = expected {
        ensure!(s.signer == expected, "record signer does not match the supplied public key");
        "pinned key"
    } else if s.mode == Mode::Device
        && let Some(p) = pin(&root)?
    {
        ensure!(latest(&root, &p.admin)?.devices.contains(&s.signer), "record signer is not a current device");
        "current device"
    } else {
        let local = load(&state.run_dir(id).join("record.json"))
            .context("unknown signer, verify with an independently obtained --key")?;
        ensure!(s.signature == local.signature && s.signer == local.signer, "signature differs from the local record");
        "local copy"
    };
    if json {
        println!("{}", json!({"version":1,"valid":true,"run":id,"signer":s.signer,"trust":trust,"mode":s.mode}));
    } else {
        println!("verified {id} ({trust}, {})", s.signer);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn signer_is_bound_to_the_ticket_and_current_roster() {
        let state_dir = tempfile::tempdir().unwrap();
        let state = State::at(state_dir.path().into()).unwrap();
        let admin = key::ephemeral().unwrap();
        let device = key::ephemeral().unwrap();
        let other = key::ephemeral().unwrap();
        let p = super::super::Pin { admin: key::public(&admin), device: key::public(&device) };
        let roster = super::super::Roster::signed(&admin, 1, vec![p.device.clone()]).unwrap();
        super::super::install(&state, &p, &roster).unwrap();
        let file = state.root.join("signed.json");
        let signed = Signed::seal(&device, Mode::Device, json!({"run":"abc","exit":9})).unwrap();
        fs::write(&file, serde_json::to_vec(&signed).unwrap()).unwrap();
        assert!(verify_file(&state, &file, None, false).is_ok());
        let roster = super::super::Roster::signed(&admin, 2, vec![key::public(&other)]).unwrap();
        super::super::update(&directory(&state), &p, &roster).unwrap();
        assert!(verify_file(&state, &file, None, false).is_err());
        assert!(verify_file(&state, &file, Some(&p.device), false).is_ok());
    }
}
