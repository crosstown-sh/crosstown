//! The local-only mode binds a fresh signing key to a kernel-authenticated
//! connection. An enrolled service also requires membership in its signed
//! roster. Never use the local-only mode on a network transport.
pub mod agent;
pub mod approval;
mod key;
pub(crate) use key::ephemeral;
pub mod pair;
pub(crate) mod peer;
pub mod record;
pub(crate) mod worker;

use crate::state::State;
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::{Signature, VerifyingKey};
use ring::signature::Ed25519KeyPair;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const ROSTER: &str = "crosstown/roster/v1";
const LOCAL: &str = "crosstown/local-request/v2";

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode<const N: usize>(value: &str) -> Result<[u8; N]> {
    ensure!(
        value.len() == 2 * N && value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "invalid key or signature encoding"
    );
    let mut result = [0; N];
    for (index, out) in result.iter_mut().enumerate() {
        *out = u8::from_str_radix(&value[2 * index..2 * index + 2], 16)?;
    }
    Ok(result)
}

// A public key supplied by a peer must be validated even when the
// connection itself has already passed the kernel credential checks.
pub(crate) fn verifying_key(id: &str) -> Result<VerifyingKey> {
    let key = VerifyingKey::from_bytes(&decode::<32>(id)?).map_err(|_| anyhow::anyhow!("invalid signature key"))?;
    ensure!(!key.is_weak(), "invalid signature key");
    Ok(key)
}

pub(crate) fn verify(id: &str, msg: &[u8], signature: &str) -> Result<()> {
    verifying_key(id)?
        .verify_strict(msg, &Signature::from_bytes(&decode::<64>(signature)?))
        .map_err(|_| anyhow::anyhow!("invalid signature"))
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Pin {
    admin: String,
    device: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Roster {
    revision: u64,
    devices: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    agents: Vec<agent::Grant>,
    signature: String,
}

impl Roster {
    fn payload(&self, admin: &str) -> Result<Vec<u8>> {
        if self.agents.is_empty() {
            return Ok(serde_json::to_vec(&(ROSTER, admin, self.revision, &self.devices))?);
        }
        Ok(serde_json::to_vec(&(
            "crosstown/roster/v2",
            admin,
            self.revision,
            &self.devices,
            serde_json::to_value(&self.agents)?,
        ))?)
    }

    fn signed(admin: &Ed25519KeyPair, revision: u64, mut devices: Vec<String>) -> Result<Self> {
        devices.sort();
        let mut r = Self { revision, devices, agents: Vec::new(), signature: String::new() };
        r.signature = hex(admin.sign(&r.payload(&key::public(admin))?).as_ref());
        Ok(r)
    }

    fn advance(&mut self, admin: &Ed25519KeyPair) -> Result<()> {
        self.revision = self.revision.checked_add(1).context("revision overflow")?;
        self.devices.sort();
        self.agents.sort_by(|a, b| a.key.cmp(&b.key));
        self.signature = hex(admin.sign(&self.payload(&key::public(admin))?).as_ref());
        ensure!(serde_json::to_vec(self)?.len() <= 127 * 1024, "roster exceeds 127 KiB");
        Ok(())
    }

    fn active(&self, id: &str) -> Option<&agent::Grant> {
        self.agents.iter().find(|a| a.key == id && a.expires > crate::time::now_s() && self.devices.contains(&a.issuer))
    }

    fn check(&self, admin: &str) -> Result<()> {
        ensure!(
            self.revision > 0 && self.devices.len() <= 1024 && self.devices.windows(2).all(|p| p[0] < p[1]),
            "invalid roster"
        );
        for id in &self.devices {
            verifying_key(id)?;
        }
        ensure!(self.agents.windows(2).all(|p| p[0].key < p[1].key), "invalid agent ordering");
        let mut names = std::collections::BTreeSet::new();
        for a in &self.agents {
            a.check()?;
            ensure!(
                a.key != admin
                    && !self.devices.contains(&a.key)
                    && self.devices.contains(&a.issuer)
                    && names.insert(&a.name),
                "invalid agent grant"
            );
        }
        verify(admin, &self.payload(admin)?, &self.signature).context("invalid admin signature on roster")
    }
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let m = f.metadata()?;
    ensure!(m.is_file() && m.len() <= 128 * 1024, "invalid identity record");
    let mut buf = Vec::new();
    f.take(128 * 1024 + 1).read_to_end(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

fn persist(path: &Path, data: &impl Serialize) -> Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(&serde_json::to_vec(data)?)?;
    f.sync_all()?;
    Ok(())
}

fn directory(state: &State) -> PathBuf {
    state.root.join("identity")
}

pub(crate) fn device_id(state: &State) -> Result<Option<String>> {
    Ok(pin(&directory(state))?.map(|p| p.device))
}

fn pin(root: &Path) -> Result<Option<Pin>> {
    let meta = match root.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    // SAFETY: geteuid has no preconditions.
    ensure!(
        meta.is_dir() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() },
        "unsafe identity directory"
    );
    let p: Pin = read(&root.join("pin.json")).context("missing or damaged device pin")?;
    verifying_key(&p.admin)?;
    verifying_key(&p.device)?;
    ensure!(p.admin != p.device, "admin and device keys must be distinct");
    Ok(Some(p))
}

fn roster_path(root: &Path, revision: u64) -> PathBuf {
    root.join(format!("roster-{revision:020}.json"))
}

fn latest(root: &Path, admin: &str) -> Result<Roster> {
    let mut highest = 0;
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if let Some(n) = name.strip_prefix("roster-").and_then(|s| s.strip_suffix(".json")) {
            highest = highest.max(n.parse()?);
        }
    }
    let r: Roster = read(&roster_path(root, highest)).context("missing or damaged roster")?;
    ensure!(highest == r.revision, "roster revision mismatch");
    r.check(admin)?;
    Ok(r)
}

fn update(root: &Path, p: &Pin, r: &Roster) -> Result<()> {
    r.check(&p.admin)?;
    ensure!(r.revision > latest(root, &p.admin)?.revision, "stale roster");
    let tmp = root.join(format!(".incoming-{}", crate::time::nonce()));
    persist(&tmp, r)?;
    fs::rename(tmp, roster_path(root, r.revision))?;
    File::open(root)?.sync_all()?;
    Ok(())
}

fn install(state: &State, p: &Pin, first: &Roster) -> Result<()> {
    let root = directory(state);
    ensure!(pin(&root)?.is_none(), "already enrolled");
    first.check(&p.admin)?;
    ensure!(p.admin != p.device && first.devices.contains(&p.device), "roster does not enrol this device");
    let tmp = state.root.join(format!(".identity-{}", crate::time::nonce()));
    fs::DirBuilder::new().mode(0o700).create(&tmp)?;
    persist(&tmp.join("pin.json"), p)?;
    persist(&tmp.join("record-key.json"), &p.device)?;
    persist(&roster_path(&tmp, first.revision), first)?;
    File::open(&tmp)?.sync_all()?;
    fs::rename(&tmp, &root)?;
    File::open(&state.root)?.sync_all()?;
    Ok(())
}

pub fn device(state: &State, action: &str, value: Option<&str>) -> Result<i32> {
    let root = directory(state);
    let _guard = state.lock("identity.lock")?;
    let mut current = pin(&root)?;
    ensure!(
        matches!(action, "import" | "revoke") == value.is_some(),
        "supply a file for import or a public device key for revoke"
    );
    if action == "status" && current.is_none() {
        println!("local only (same-user socket, session keys)");
        return Ok(0);
    }
    if action != "status" && action != "export" {
        ensure!(!agent::present(), "agents cannot manage device trust");
    }
    if action == "init" && current.is_none() {
        pair::Vault::System.initialize_locked(state)?;
        current = pin(&root)?;
    }
    let p = current.context("device is not enrolled")?;
    let mut roster = latest(&root, &p.admin)?;
    if action == "init" && !root.join("record-key.json").try_exists()? {
        ensure!(roster.devices.contains(&p.device), "device revoked");
        key::load(&p.device)?;
        persist(&root.join("record-key.json"), &p.device)?;
    }
    match action {
        "export" => {
            println!("{}", serde_json::to_string_pretty(&roster)?);
            return Ok(0);
        }
        "import" => {
            roster = read(Path::new(value.context("expected a signed roster file")?))?;
            update(&root, &p, &roster)?;
        }
        "revoke" => {
            let id = value.context("expected device public key")?;
            ensure!(id != p.device, "cannot revoke this device here");
            let index = roster.devices.iter().position(|d| d == id).context("unknown device")?;
            roster.devices.remove(index);
            roster.agents.retain(|a| a.issuer != id);
            roster.advance(&key::load(&p.admin)?)?;
            update(&root, &p, &roster)?;
        }
        "status" | "init" => (),
        _ => bail!("unknown device action"),
    }
    println!(
        "device {}\nadmin {}\nroster revision {} ({} devices)",
        p.device,
        p.admin,
        roster.revision,
        roster.devices.len()
    );
    if !roster.devices.contains(&p.device) {
        println!("this device has been revoked");
    }
    Ok(0)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope<T> {
    device: String,
    sequence: u64,
    request: T,
    signature: String,
}

impl<T: Serialize> Envelope<T> {
    fn payload(&self, challenge: &str) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(LOCAL, challenge, self.sequence, &self.device, &self.request))?)
    }
}

pub struct Signer {
    key: std::sync::Arc<Ed25519KeyPair>,
    sequence: u64,
}

impl Signer {
    pub fn local(root: &Path, enrolled: bool) -> Result<Self> {
        let p = pin(&root.join("identity"))?;
        ensure!(enrolled == p.is_some(), "daemon enrolment mismatch");
        let key = if let Some(key) = agent::signing_key()? {
            ensure!(enrolled, "agent needs an enrolled daemon");
            key
        } else if let Some(p) = p {
            key::load(&p.device)?.into()
        } else {
            key::ephemeral()?.into()
        };
        Ok(Self { key, sequence: 0 })
    }
    pub fn sign<T: Serialize>(&mut self, request: T, challenge: &str) -> Result<Envelope<T>> {
        decode::<32>(challenge)?;
        let mut e =
            Envelope { device: key::public(&self.key), sequence: self.sequence, request, signature: String::new() };
        e.signature = hex(self.key.sign(&e.payload(challenge)?).as_ref());
        self.sequence = self.sequence.checked_add(1).context("sequence exhausted")?;
        Ok(e)
    }
}

pub struct Authority {
    root: PathBuf,
    current: Option<(Pin, Roster)>,
}

impl Authority {
    /// Public membership only. No keychain operation or claim about reachability.
    pub fn device_status(&self) -> serde_json::Value {
        let Some((p, roster)) = &self.current else {
            return serde_json::json!({"status":"local"});
        };
        let status = if roster.devices.contains(&p.device) { "trusted" } else { "revoked" };
        serde_json::json!({
            "status":status, "revision":roster.revision.to_string(), "admin":p.admin,
            "device":p.device, "devices":roster.devices
        })
    }

    pub fn open(state: &State) -> Result<Self> {
        let root = directory(state);
        let current = if let Some(p) = pin(&root)? {
            let roster = latest(&root, &p.admin)?;
            Some((p, roster))
        } else {
            None
        };
        Ok(Self { root, current })
    }
    pub fn enrolled(&self) -> bool {
        self.current.is_some()
    }
    pub fn refresh(&mut self) -> Result<()> {
        if let Some((p, r)) = &mut self.current {
            ensure!(pin(&self.root)?.as_ref() == Some(p), "admin pin changed");
            let newer = latest(&self.root, &p.admin)?;
            ensure!(newer.revision > r.revision || newer == *r, "stale or conflicting roster");
            *r = newer;
        }
        Ok(())
    }
    pub fn active_grants(&self) -> impl Iterator<Item = &agent::Grant> {
        self.current.iter().flat_map(|(_, r)| r.agents.iter()).filter(|g| g.expires > crate::time::now_s())
    }
    pub fn grant(&self, id: &str) -> Option<&agent::Grant> {
        self.current.as_ref()?.1.active(id)
    }
    pub fn permits(&self, device: &str) -> bool {
        self.current.as_ref().is_none_or(|(_, r)| r.devices.iter().any(|d| d == device) || r.active(device).is_some())
    }
}

pub struct Verifier {
    pub challenge: String,
    sequence: u64,
    device: Option<String>,
}

impl Verifier {
    pub fn new() -> Result<Self> {
        Ok(Self { challenge: hex(&key::random()?), sequence: 0, device: None })
    }

    pub fn grant<'a>(&self, authority: &'a Authority) -> Option<&'a agent::Grant> {
        authority.grant(self.device.as_deref()?)
    }
    pub fn permitted(&self, authority: &Authority) -> bool {
        self.device.as_deref().is_some_and(|d| authority.permits(d))
    }

    pub fn check<T: Serialize>(&mut self, e: Envelope<T>, authority: &Authority) -> Result<T> {
        ensure!(e.sequence == self.sequence, "replayed or out-of-order request");
        ensure!(self.device.as_ref().is_none_or(|id| id == &e.device), "device changed within a connection");
        verify(&e.device, &e.payload(&self.challenge)?, &e.signature)?;
        ensure!(authority.permits(&e.device), "device is not on the current roster");
        self.sequence = self.sequence.checked_add(1).context("sequence exhausted")?;
        self.device = Some(e.device);
        Ok(e.request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_weak_keys_before_any_request_or_roster_can_use_them() {
        let admin = key::ephemeral().unwrap();
        for invalid in ["00".repeat(32), format!("01{}", "00".repeat(31))] {
            assert!(verifying_key(&invalid).is_err());
            let roster = Roster::signed(&admin, 1, vec![invalid.clone()]).unwrap();
            assert!(roster.check(&key::public(&admin)).is_err());
            for n in 0..32 {
                assert!(verify(&invalid, &[n], "00".repeat(64).as_str()).is_err());
            }
        }
        assert!(verify(&key::public(&admin), b"status", &"00".repeat(64)).is_err());
    }

    #[test]
    fn changing_content_replaying_a_frame_and_switching_keys_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::at(tmp.path().into()).unwrap();
        let auth = Authority::open(&state).unwrap();
        let mut connection = Verifier::new().unwrap();
        let mut client = Signer::local(&state.root, false).unwrap();
        let signed = client.sign("status", &connection.challenge).unwrap();
        let bytes = serde_json::to_vec(&signed).unwrap();
        let copy = || serde_json::from_slice::<Envelope<String>>(&bytes).unwrap();
        let mut forged = copy();
        forged.request = "stop".into();
        assert!(connection.check(forged, &auth).is_err());
        assert!(Verifier::new().unwrap().check(copy(), &auth).is_err());
        assert_eq!(connection.check(copy(), &auth).unwrap(), "status");
        assert!(connection.check(copy(), &auth).is_err());
        let mut other = Signer::local(&state.root, false).unwrap();
        other.sequence = 1;
        assert!(connection.check(other.sign("stop", &connection.challenge).unwrap(), &auth).is_err());
        assert_eq!(connection.check(client.sign("stop", &connection.challenge).unwrap(), &auth).unwrap(), "stop");
    }

    #[test]
    fn signed_changes_are_monotone_and_revocation_reaches_existing_connections() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::at(tmp.path().into()).unwrap();
        let root = directory(&state);
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let admin = key::ephemeral().unwrap();
        let mut device = Signer { key: key::ephemeral().unwrap().into(), sequence: 0 };
        let p = Pin { admin: key::public(&admin), device: key::public(&device.key) };
        let original = Roster::signed(&admin, 1, vec![p.device.clone()]).unwrap();
        persist(&root.join("pin.json"), &p).unwrap();
        persist(&roster_path(&root, 1), &original).unwrap();
        let mut auth = Authority::open(&state).unwrap();
        assert!(auth.enrolled());
        assert!(Signer::local(&state.root, false).is_err());
        let mut connection = Verifier::new().unwrap();
        let wait = device.sign("wait", &connection.challenge).unwrap();
        assert!(connection.check(wait, &auth).is_ok());
        assert!(connection.permitted(&auth));
        let attacker = key::ephemeral().unwrap();
        let wrong = Roster::signed(&attacker, 2, vec![key::public(&attacker)]).unwrap();
        assert!(update(&root, &p, &wrong).is_err());
        let mut tampered = original.clone();
        tampered.revision = 2;
        assert!(update(&root, &p, &tampered).is_err());
        let revoked = Roster::signed(&admin, 2, vec![]).unwrap();
        update(&root, &p, &revoked).unwrap();
        auth.refresh().unwrap();
        assert!(!connection.permitted(&auth));
        assert!(connection.check(device.sign("publish", &connection.challenge).unwrap(), &auth).is_err());
        assert!(update(&root, &p, &original).is_err());
        assert!(update(&root, &p, &Roster::signed(&admin, 2, vec![p.device.clone()]).unwrap()).is_err());
        assert!(!Authority::open(&state).unwrap().permits(&p.device));
        fs::write(roster_path(&root, 2), serde_json::to_vec(&original).unwrap()).unwrap();
        assert!(Authority::open(&state).is_err());
        fs::remove_file(roster_path(&root, 2)).unwrap();
        assert!(auth.refresh().is_err());
    }
}
