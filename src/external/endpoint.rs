//! Endpoint data from an authenticated provider. Decode it only when
//! connecting. Bad or disappeared connection details cannot block cleanup
//! by immutable account, resource ID and lease.
use super::{Spec, host, machine_name};
use crate::{config::Target, kind::ssh::Remote, state::State};
use anyhow::{Context, Result, ensure};
use russh::keys::ssh_key::{Algorithm, HashAlg, PublicKey};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

pub(super) fn validate(t: &Target, spec: &Spec) -> Result<()> {
    if spec.pinned_ssh {
        ensure!(
            t.ssh_options.is_empty() && t.ssh.as_ref().is_none_or(|cmd| cmd.len() == 1 && !cmd[0].is_empty()),
            "pinned_ssh requires SSH without extra arguments or ssh_options"
        );
        ensure!(t.port != Some(0), "invalid pinned SSH port");
    }
    if let Some(cli) = &spec.cli {
        if spec.pinned_ssh {
            let port = cli.port.as_deref().context("pinned_ssh requires a CLI port pointer")?;
            let keys = cli.host_keys.as_deref().context("pinned_ssh requires a CLI host_keys pointer")?;
            ensure!(
                port.starts_with('/')
                    && keys.starts_with('/')
                    && keys != port
                    && port != cli.address
                    && keys != cli.address,
                "invalid provider SSH field pointers"
            );
        } else {
            ensure!(
                cli.port.is_none() && cli.host_keys.is_none(),
                "CLI port and host_keys pointers require pinned_ssh"
            );
        }
    }
    Ok(())
}

/// An SSH login key made for one lease, in a fresh private directory that
/// goes when the last connection using it closes. A built-in driver registers
/// its public half with the provider. It never leaves this machine.
pub(crate) struct Identity {
    _dir: tempfile::TempDir,
    pub(crate) path: PathBuf,
    pub(crate) public: String,
}

impl Identity {
    pub(crate) fn new() -> Result<Self> {
        use ring::rand::{SecureRandom, SystemRandom};
        use russh::keys::{
            PrivateKey,
            ssh_key::{LineEnding, private::Ed25519Keypair},
        };
        use std::{
            io::Write,
            os::unix::fs::{OpenOptionsExt, PermissionsExt},
        };
        let mut seed = zeroize::Zeroizing::new([0u8; 32]);
        SystemRandom::new().fill(seed.as_mut()).map_err(|_| anyhow::anyhow!("no entropy for an SSH login key"))?;
        let key: PrivateKey = Ed25519Keypair::from_seed(&seed).into();
        let text = key.to_openssh(LineEnding::LF).map_err(|_| anyhow::anyhow!("can't encode an SSH login key"))?;
        // OpenSSH expands the path again. Keep it short and token-free.
        let dir = tempfile::Builder::new()
            .prefix("xt-login-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let path = dir.path().join("id_ed25519");
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        let public = key.public_key().to_openssh().map_err(|_| anyhow::anyhow!("can't encode an SSH login key"))?;
        Ok(Self { _dir: dir, path, public })
    }
}

impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        self.public == other.public
    }
}

impl Eq for Identity {}

pub(super) struct Fields {
    address: Value,
    port: Value,
    keys: Value,
    /// The login the provider names for this machine, if it names one.
    user: Option<String>,
    identity: Option<Arc<Identity>>,
}

impl Fields {
    pub(super) fn read(v: &Value, spec: &Spec) -> Self {
        let cli = spec.cli.as_ref();
        let field = |p: &str| v.pointer(p).cloned().unwrap_or_default();
        let address = field(cli.map_or("/address", |c| &c.address));
        if !spec.pinned_ssh {
            return Self { address, port: Value::Null, keys: Value::Null, user: None, identity: None };
        }
        Self {
            address,
            port: field(cli.and_then(|c| c.port.as_deref()).unwrap_or("/port")),
            keys: field(cli.and_then(|c| c.host_keys.as_deref()).unwrap_or("/host_keys")),
            user: None,
            identity: None,
        }
    }

    /// No endpoint yet: the machine exists but can't take SSH.
    pub(super) fn none() -> Self {
        Self { address: Value::Null, port: Value::Null, keys: Value::Null, user: None, identity: None }
    }

    /// An endpoint a built-in driver read from the authenticated provider.
    pub(super) fn provided(address: &str, port: u16, keys: Vec<String>, user: &str, identity: Arc<Identity>) -> Self {
        Self {
            address: address.into(),
            port: port.into(),
            keys: keys.into(),
            user: Some(user.to_owned()),
            identity: Some(identity),
        }
    }

    pub(super) fn ready(&self) -> bool {
        !self.address.is_null() && self.address.as_str() != Some("")
    }

    pub(super) fn endpoint(&self, t: &Target) -> Result<Endpoint> {
        ensure!(
            self.user.is_none() || t.user.is_none() || self.user == t.user,
            "provider SSH user differs from target"
        );
        let user = self.user.as_deref().or(t.user.as_deref());
        let host = host(self.address.as_str().context("invalid provider address field")?, user)?;
        if !t.machine.as_ref().is_some_and(|spec| spec.pinned_ssh) {
            return Ok(Endpoint { host, port: t.port, keys: vec![], fingerprints: vec![], identity: None });
        }
        let port = self
            .port
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .filter(|p| *p > 0)
            .context("missing or invalid provider SSH port")?;
        ensure!(t.port.is_none_or(|expected| expected == port), "provider SSH port differs from target");
        let keys = self
            .keys
            .as_array()
            .filter(|list| (1..=16).contains(&list.len()))
            .context("missing or invalid provider SSH host keys")?;
        let mut pins = BTreeMap::new();
        for key in keys {
            let raw = key.as_str().context("invalid provider SSH key")?;
            ensure!(
                raw.len() <= 16384
                    && raw.split(' ').count() == 2
                    && raw.bytes().all(|b| b.is_ascii_graphic() || b == b' '),
                "expected only SSH key type and base64 data"
            );
            let parsed =
                PublicKey::from_openssh(raw).map_err(|_| anyhow::anyhow!("invalid provider SSH public key"))?;
            ensure!(parsed.to_openssh().ok().as_deref() == Some(raw), "noncanonical provider SSH host key");
            ensure!(
                matches!(parsed.algorithm(), Algorithm::Ed25519 | Algorithm::Ecdsa { .. } | Algorithm::Rsa { .. }),
                "unsupported provider SSH host key type"
            );
            let fingerprint = parsed.fingerprint(HashAlg::Sha256).to_string();
            ensure!(pins.insert(raw.to_owned(), fingerprint).is_none(), "duplicate provider SSH host key");
        }
        let (keys, fingerprints) = pins.into_iter().unzip();
        Ok(Endpoint { host, port: Some(port), keys, fingerprints, identity: self.identity.clone() })
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct Endpoint {
    host: String,
    port: Option<u16>,
    pub(super) keys: Vec<String>,
    fingerprints: Vec<String>,
    #[serde(skip)]
    identity: Option<Arc<Identity>>,
}

impl Endpoint {
    pub(super) fn receipt(&self) -> Option<crate::state::ci::SshPins> {
        let port = self.port?;
        (!self.fingerprints.is_empty())
            .then(|| crate::state::ci::SshPins { port, allowed_fingerprints: self.fingerprints.clone() })
    }

    pub(super) fn remote(&self, t: &Target, state: &State, name: &str) -> Result<Remote> {
        let mut destination = t.clone();
        destination.host = Some(self.host.clone());
        destination.port = self.port;
        let mut remote = Remote::new(&destination, state)?;
        if !self.keys.is_empty() {
            ensure!(machine_name(name), "invalid SSH host alias");
            remote.pin_endpoint(name, &self.keys)?;
        }
        if let Some(identity) = &self.identity {
            remote.use_identity(&identity.path, identity.clone())?;
        }
        Ok(remote)
    }
}

#[cfg(test)]
mod tests;
