//! A dedicated, outbound-only worker. The service manager supplies the
//! private seed at runtime. Never generate a replacement on a failed boot.
mod setup;
pub(crate) use setup::Options;

use super::{Authority, Server, Signals, State, agent, direct, key, private, relay, trusted, verifying_key};
use crate::{identity::pair::Vault, state::write_atomic, worker_queue, worker_vm};
use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{IsTerminal, Read},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use zeroize::Zeroizing;

const ROOT: &str = "/var/lib/crosstown-worker";
const WORK: &str = worker_queue::SERVICE_WORK;

#[derive(Parser)]
#[command(name = "xtd worker-service", about = "Start the dedicated systemd VM worker")]
struct Args {
    /// Pair once in a private terminal instead of serving jobs
    #[arg(long)]
    pair_at: Option<SocketAddr>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    admin: String,
    target: String,
    relay: SocketAddr,
    allow_keys: Vec<String>,
    #[serde(default)]
    allow_agents: bool,
    queue: toml::Table,
    lend: Option<toml::Table>,
}

impl Settings {
    fn queue_policy(&self, state_dir: &Path) -> Result<String> {
        verifying_key(&self.admin)?;
        ensure!(private(self.relay) && self.relay.port() != 0, "use a private relay with a fixed port");
        ensure!(!self.allow_keys.is_empty(), "explicit worker keys required");
        let mut keys = BTreeSet::new();
        for k in &self.allow_keys {
            verifying_key(k)?;
            ensure!(k != &self.admin && keys.insert(k), "duplicate key or administrator signing key in allow_keys");
        }
        let mut queue = self.queue.clone();
        ensure!(!queue.contains_key("lend"), "use a separate [lend] table");
        if let Some(lend) = &self.lend {
            queue.insert("lend".into(), lend.clone().into());
        }
        let trust = toml::Table::from_iter([
            ("target".into(), toml::Value::from(self.target.clone())),
            ("state_dir".into(), toml::Value::from(state_dir.to_str().context("non-UTF-8 state path")?)),
            ("allow_agents".into(), toml::Value::from(self.allow_agents)),
        ]);
        ensure!(queue.insert("trust".into(), trust.into()).is_none(), "worker trust is managed by the service");
        queue.entry("minimum_runtime").or_insert(toml::Value::from("vm"));
        let text = toml::to_string(&queue)?;
        worker_queue::service_policy(&text)?;
        Ok(text)
    }

    fn authorize(&self, auth: &Authority, vault: &Vault) -> Result<ring::signature::Ed25519KeyPair> {
        let (pin, roster) = trusted(auth)?;
        ensure!(pin.admin == self.admin, "worker administrator changed");
        ensure!(
            self.allow_keys.iter().any(|k| {
                k != &pin.device
                    && (roster.devices.contains(k)
                        || self.allow_agents && roster.active(k).is_some_and(|g| g.allows(&self.target)))
            }),
            "no allowed caller is currently authorized for this worker"
        );
        vault.load(&pin.device)
    }
}

fn credential(dir: &Path, name: &str, limit: u64) -> Result<Zeroizing<Vec<u8>>> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(dir.join(name))?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.len() <= limit && meta.mode() & 0o007 == 0, "invalid service credential {name}");
    let mut bytes = Zeroizing::new(Vec::with_capacity(limit as usize + 1));
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 == meta.len(), "service credential changed");
    Ok(bytes)
}

fn read_identity(dir: &Path) -> Result<(Settings, Vault)> {
    let config = credential(dir, "worker.toml", 65536)?;
    let settings: Settings =
        toml::from_str(std::str::from_utf8(&config)?).map_err(|_| anyhow::anyhow!("invalid worker.toml"))?;
    let data = credential(dir, "device", 32)?;
    ensure!(data.len() == 32 && data.iter().any(|&b| b != 0), "invalid service device credential");
    let mut seed = Zeroizing::new([0; 32]);
    seed.copy_from_slice(&data);
    let admin = settings.admin.clone();
    Ok((settings, Vault::Worker { seed, admin }))
}

fn private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        other => other?,
    }
    let meta = fs::symlink_metadata(path)?;
    // SAFETY: geteuid has no preconditions.
    let owner = unsafe { libc::geteuid() };
    ensure!(
        owner != 0 && meta.uid() == owner && meta.is_dir() && meta.mode() & 0o077 == 0,
        "use a private directory under the dedicated worker account"
    );
    Ok(())
}

fn prepare(work: &Path, queue: &str, vm: &[u8]) -> Result<()> {
    private_dir(work)?;
    // A missing or malformed replacement cannot relax the admission floor.
    let lending = worker_queue::service_policy(queue)?;
    let engine = worker_vm::service_engine(std::str::from_utf8(vm)?)?;
    if let Some((policy, slots)) = lending {
        engine.check_lending(policy, slots)?;
    }
    write_atomic(&work.join("vm.toml"), vm)?;
    write_atomic(&work.join("queue.toml"), queue.as_bytes())?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn ready() -> Result<()> {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixDatagram},
        },
    };
    let addr = std::env::var_os("NOTIFY_SOCKET").context("systemd notification socket missing")?;
    let addr = if let Some(name) = addr.as_bytes().strip_prefix(b"@") {
        SocketAddr::from_abstract_name(name)?
    } else {
        SocketAddr::from_pathname(addr)?
    };
    UnixDatagram::unbound()?.send_to_addr(b"READY=1", &addr)?;
    Ok(())
}

pub(crate) fn run() -> Result<i32> {
    let args = Args::parse_from(std::env::args_os().skip(1));
    ensure!(cfg!(all(target_os = "linux", target_arch = "x86_64")), "installed VM worker requires Linux x86-64");
    ensure!(
        !agent::present() && std::env::var_os("XT_DIRECT_CALLER").is_none(),
        "worker service requires local authority"
    );
    let signals = Signals::install()?;
    let env_path = |name| -> Result<PathBuf> {
        let dir = PathBuf::from(std::env::var_os(name).context("start through the system service manager")?);
        ensure!(dir.is_absolute(), "invalid service path");
        Ok(dir)
    };
    let root = env_path("STATE_DIRECTORY")?;
    ensure!(root == Path::new(ROOT), "wrong service state directory");
    let dir = env_path("CREDENTIALS_DIRECTORY")?;
    let state_dir = root.join("state");
    private_dir(&state_dir)?;
    let state = State::at(state_dir)?;
    let _lock = state.try_lock("service.lock")?.context("the worker is already in use")?;
    let (settings, mut vault) = read_identity(&dir)?;
    let queue = settings.queue_policy(&state.root)?;
    if let Some(address) = args.pair_at {
        ensure!(std::io::stderr().is_terminal(), "use an interactive terminal to pair the worker");
        let incoming = vault.listen(&state, address)?;
        eprintln!("Worker public key {}", incoming.public_key());
        eprintln!("Run xt pair --approve {} on the admin device", incoming.address()?);
        eprintln!("One-time code {} (expires in two minutes)", incoming.display_code().as_str());
        let (device, admin) = incoming.wait(&state, Box::new(|| false))?;
        println!("Paired worker {device} with admin {admin}");
        return Ok(0);
    }
    let auth = Authority::open(&state)?;
    let signer = Arc::new(settings.authorize(&auth, &vault)?);
    drop(vault);
    let vm = credential(&dir, "vm.toml", 65536)?;
    worker_vm::service_engine(std::str::from_utf8(&vm)?)?.check_all()?;
    let work = PathBuf::from(WORK);
    prepare(&work, &queue, &vm)?;
    let mut server = Server::new(state, auth, signer.clone(), None)?;
    server.worker = Some(direct::Worker::open(&server.state, work, settings.allow_keys, std::env::current_exe()?)?);
    #[cfg(target_os = "linux")]
    ready()?;
    eprintln!("Offering VM worker {} via private relay for {}", key::public(&signer), settings.target);
    relay::offer(&server, &signer, settings.relay, None, || signals.stop().is_some())?;
    Ok(0)
}

#[cfg(test)]
mod tests;
