//! Native worker operations on an explicitly enabled, pinned peer.
//! There is no server-side shell command parser. The listener chooses the
//! executable, worker directory, policy and set of trusted public keys.
mod routes;
pub(crate) mod session;
mod stream;
use super::*;
use crate::{config::Target, worker_queue};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) fn review(device: &str) -> Result<Vec<u8>> {
    let state = State { root: State::path() };
    let auth = Authority::open(&state)?;
    let (pin, roster) = trusted(&auth)?;
    ensure!(device != pin.device && roster.devices.iter().any(|d| d == device), "choose another paired device");
    Ok(serde_json::to_vec(&(&pin.admin, &pin.device, roster.revision, &roster.signature))?)
}

const RELAY: &str = "relay://";

pub(crate) fn transport(t: &Target) -> &'static str {
    if t.host.as_deref().is_some_and(|s| s.starts_with(RELAY)) {
        "relay"
    } else if t.fallbacks.iter().flatten().any(|s| s.starts_with(RELAY)) {
        "relay_fallback"
    } else {
        "direct"
    }
}

pub(crate) fn discovers(t: &Target) -> bool {
    t.host.iter().chain(t.fallbacks.iter().flatten()).any(|s| s == "discover" || s.starts_with("discover://"))
}

pub(crate) fn valid_address(host: &str) -> bool {
    routes::parse(std::iter::once(host)).is_ok()
}

fn address(host: &str) -> Result<(SocketAddr, bool)> {
    let bare = host.strip_prefix(RELAY);
    let addr: SocketAddr = bare.unwrap_or(host).parse().context("host must be a private IP address with port")?;
    ensure!(private(addr) && addr.port() != 0, "use a private IP address with a nonzero port");
    Ok((addr, bare.is_some()))
}

pub(crate) fn validate(t: &Target) -> Result<()> {
    routes::configured(t)?;
    ensure!(
        t.work_dir.as_deref().is_some_and(|p| Path::new(p).is_absolute()
            && !p.ends_with('/')
            && !p.chars().any(char::is_control)
            && !p.split('/').skip(1).any(|v| matches!(v, "" | "." | ".."))),
        "use an absolute worker directory"
    );
    ensure!(
        t.port.is_none() && t.ssh.is_none() && t.ssh_options.is_empty() && t.identity.is_none() && t.xtd_path.is_none(),
        "direct workers cannot use SSH settings or an xtd upload"
    );
    ensure!(
        t.is_own() && t.worker_queue && t.worker_device.is_some(),
        "direct execution requires a signed owned worker"
    );
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Endpoint {
    exe: PathBuf,
    address: String,
    device: String,
    target: String,
    state: PathBuf,
}

impl Endpoint {
    pub(crate) fn new(t: &Target, state: &State) -> Result<Self> {
        validate(t)?;
        ensure!(
            agent::current(state)?.is_none() || agent::signing_key()?.is_some() || session::active(),
            "direct worker requires the original agent key"
        );
        Ok(Self {
            exe: std::env::current_exe()?,
            address: routes::configured(t)?.join(","),
            device: t.worker_device.clone().context("missing peer key")?,
            target: t.peer_name.clone().context("missing peer target")?,
            state: state.root.clone(),
        })
    }

    pub(crate) fn command(&self, helper: Option<&str>, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.arg("__peer-io")
            .arg(&self.address)
            .arg(&self.device)
            .arg(&self.target)
            .arg(helper.or(session::helper()).unwrap_or_default())
            .env("XT_STATE_DIR", &self.state)
            .env_remove("XT_ASKPASS");
        let credential = if session::active() { session::pass(&mut cmd) } else { agent::client_credential(&mut cmd) };
        cmd.args(args);
        if credential.is_err() {
            // A failed agent delegation must never select the member key.
            cmd.env("XT_KEY", "invalid");
        }
        cmd
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Channel {
    pub(super) target: String,
    pub(super) helper: Option<String>,
    pub(super) args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) session: Option<Box<session::Permit>>,
}

pub(super) struct Worker {
    dir: PathBuf,
    allowed: Vec<String>,
    exe: PathBuf,
    hash: String,
    waiters: Arc<()>,
    forwards: Arc<()>,
    #[cfg(test)]
    pub(super) drop_follow: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(super) offline: std::sync::atomic::AtomicBool,
}

fn name(s: &str) -> bool {
    config::valid_name(s) && !s.starts_with('.') && s.len() <= 255
}
fn slot(s: &str, max: u32) -> bool {
    s.parse::<u32>().is_ok_and(|v| (1..=max).contains(&v) && v.to_string() == s)
}

impl Worker {
    pub(super) fn open(state: &State, dir: PathBuf, allowed: Vec<String>, exe: PathBuf) -> Result<Self> {
        ensure!(!allowed.is_empty(), "explicit worker keys required");
        for k in &allowed {
            verifying_key(k)?;
        }
        let meta = std::fs::symlink_metadata(&dir)?;
        // SAFETY: geteuid takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            uid != 0 && dir.is_absolute() && meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
            "use a private worker directory owned by this non-root user (mode 0700)"
        );
        worker_queue::direct_policy(&dir, state)?;
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join("run"))?;
        ensure!(std::fs::symlink_metadata(dir.join("run"))?.is_dir(), "invalid worker run directory");
        let hash = crate::helper_version(&exe)?;
        Ok(Self {
            dir,
            allowed,
            exe,
            hash,
            waiters: Arc::new(()),
            forwards: Arc::new(()),
            #[cfg(test)]
            drop_follow: Default::default(),
            #[cfg(test)]
            offline: Default::default(),
        })
    }

    pub(super) fn check(&self, state: &State, caller: &str, channel: &Channel) -> Result<bool> {
        ensure!(self.allowed.iter().any(|k| k == caller), "caller not enabled for this worker account");
        let (target, slots, agents, minimum) = worker_queue::direct_policy(&self.dir, state)?;
        ensure!(target == channel.target, "worker target mismatch");
        let [mode, path, rest @ ..] = channel.args.as_slice() else { bail!("invalid worker channel") };
        let root = self.dir.to_str().context("worker directory needs UTF-8")?;
        if let Some(hash) = &channel.helper {
            ensure!(hash == &self.hash, "worker executable changed");
        } else {
            ensure!(
                matches!(
                    mode.as_str(),
                    "queue-signed"
                        | "probe"
                        | "inventory"
                        | "managed-inventory"
                        | "version"
                        | "vm-check"
                        | "container-check"
                        | "container-plan"
                ),
                "pin a worker version first"
            );
        }
        // Once the owner requires isolation only allow the operations needed
        // to admit, transfer, run and reconcile a guest. Leave cancellation
        // and release available when the policy changes under a live job.
        if !minimum.host() {
            use worker_queue::Runtime;
            match mode.as_str() {
                "version" | "probe" | "queue-signed" | "status" | "cancel" | "release" | "unpin" | "guest-files"
                | "guest-files-ack" | "results" | "results-ack" | "wake" => (),
                "vm-check" | "run-vm" | "pack" | "base" => minimum.require(Runtime::Vm)?,
                "container-check" | "container-plan" | "run-container" => {
                    minimum.require(Runtime::Container)?;
                }
                _ => minimum.require(Runtime::Host)?,
            }
        }
        // A fetch names a checkout below the fixed root. All other calls
        // must pass the exact root from the worker policy.
        if mode == "fetch" {
            let relative =
                path.strip_prefix(root).and_then(|s| s.strip_prefix('/')).context("outside worker directory")?;
            let mut parts = relative.split('/');
            ensure!(
                parts.next().is_some_and(name)
                    && parts.next().and_then(|s| s.strip_prefix('s')).is_some_and(|s| slot(s, slots))
                    && matches!(parts.next(), Some("src" | "machine"))
                    && !parts.any(|s| s == ".."),
                "invalid checkout"
            );
            ensure!(
                !rest.is_empty() && rest.iter().all(|p| !p.starts_with('/') && !p.split('/').any(|s| s == "..")),
                "invalid fetch"
            );
            return Ok(agents);
        }
        ensure!(path == root, "wrong worker directory");
        let valid = match (mode.as_str(), rest) {
            ("queue-signed" | "version" | "sessions", []) => true,
            ("wake", [target, stamp, signer, signature]) => {
                channel.session.is_none()
                    && name(target)
                    && signer == caller
                    && stamp.parse::<u64>().is_ok()
                    && signature.len() == 128
                    && signature.bytes().all(|b| b.is_ascii_hexdigit())
            }
            ("attach", [lease]) => crate::lease::is_id(lease),
            ("restore", [lease, rows, cols]) => {
                channel.session.is_none() && crate::lease::is_id(lease) && slot(rows, 200) && slot(cols, 500)
            }
            ("ssh" | "ssh-once", [lease]) => {
                channel.session.is_none() && crate::lease::is_id(lease) && worker_queue::ssh_enabled(&self.dir, caller)?
            }
            ("probe" | "inventory" | "managed-inventory", [n]) | ("inventory" | "managed-inventory", [n, _]) => {
                slot(n, slots)
            }
            ("container-check" | "container-plan" | "vm-check", [image]) => crate::worker_container::valid_image(image),
            ("base", [workspace]) => name(workspace),
            ("pack" | "unpin", [workspace, run, commit]) => {
                name(workspace)
                    && name(run)
                    && matches!(commit.len(), 40 | 64)
                    && commit.bytes().all(|b| b.is_ascii_hexdigit())
            }
            ("port", [workspace, n, run, port]) => {
                name(workspace) && slot(n, slots) && name(run) && slot(port, u16::MAX.into())
            }
            ("follow", [workspace, n, run, offset]) => {
                name(workspace)
                    && slot(n, slots)
                    && name(run)
                    && offset.parse::<u64>().is_ok_and(|v| v.to_string() == *offset)
            }
            ("keys-view", [workspace, n, run]) => {
                channel.session.is_none() && name(workspace) && slot(n, slots) && name(run)
            }
            ("terminal" | "terminal-ack" | "keys", [workspace, n, run])
            | (
                "run" | "run-container" | "run-vm" | "guest-files" | "guest-files-ack" | "offer" | "cancel" | "status"
                | "results" | "results-ack" | "release",
                [workspace, n, run],
            )
            | ("reserve" | worker_queue::STREAM_RESERVE, [workspace, n, run, _, _, _, _])
            | ("outputs", [workspace, n, run, _, _, ..]) => name(workspace) && slot(n, slots) && name(run),
            _ => false,
        };
        ensure!(valid, "invalid or unsupported direct worker operation");
        Ok(agents)
    }

    pub(super) fn start(
        &self,
        server: &Server,
        mut io: stream::ServerIo,
        caller: &str,
        channel: &Channel,
        revision: u64,
        relayed: bool,
    ) -> Result<()> {
        // Long-lived queue and forwarding connections must leave
        // headroom for terminal I/O, launches and cancellation.
        let _permit = match channel.args[0].as_str() {
            "queue-signed" => {
                let permit = self.waiters.clone();
                ensure!(Arc::strong_count(&permit) <= MAX_CHANNELS / 2 + 1, "queue connection limit");
                Some(permit)
            }
            "port" | "ssh" | "ssh-once" | worker_queue::STREAM_RESERVE => {
                let permit = self.forwards.clone();
                ensure!(Arc::strong_count(&permit) <= MAX_CHANNELS / 4 + 1, "forwarding connection limit");
                Some(permit)
            }
            _ => None,
        };
        let mut ready = [0; 3];
        io.read_exact(&mut ready)?;
        ensure!(&ready == b"XT1", "expected worker channel confirmation");
        let agents = self.check(&server.state, caller, channel)?;
        let mut auth = server.authority.lock().map_err(|_| anyhow::anyhow!("worker unavailable"))?;
        auth.refresh()?;
        let (_, roster) = trusted(&auth)?;
        ensure!(
            revision == roster.revision
                && (roster.devices.iter().any(|id| id == caller)
                    || agents && roster.active(caller).is_some_and(|g| g.allows(&channel.target))),
            "worker authority changed"
        );
        if let Some(permit) = &channel.session {
            permit.check(&auth, caller, channel)?;
        }
        drop(auth);
        ensure!(self.hash == crate::helper_version(&self.exe)?, "worker executable changed, restart the listener");
        let mut cmd = Command::new(&self.exe);
        cmd.arg("1").args(&channel.args).current_dir(&self.dir).env_clear().env("XT_DIRECT_CALLER", caller);
        for k in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"] {
            if let Some(value) = std::env::var_os(k) {
                cmd.env(k, value);
            }
        }
        #[cfg(test)]
        cmd.env("HOME", &self.dir).env("TMPDIR", &self.dir).env("PATH", "/usr/bin:/bin");
        #[cfg(test)]
        if channel.session.is_some()
            && channel.args[0] == "follow"
            && (self.drop_follow.swap(false, std::sync::atomic::Ordering::SeqCst)
                || self.offline.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Ok(());
        }
        let archive = relayed && matches!(channel.args[0].as_str(), "fetch" | "outputs" | "guest-files" | "results");
        stream::serve(io, cmd, archive)
    }
}

fn connect(transport_status: &mut bool) -> Result<i32> {
    let mut args = std::env::args().skip(2);
    let routes = routes::parse(args.next().context("missing address")?.split(','))?;
    let device = args.next().context("missing device")?;
    verifying_key(&device)?;
    let target = args.next().context("missing target")?;
    let helper = args.next();
    let mut args = args.peekable();
    let state = State::open()?;
    let auth = Authority::open(&state)?;
    let (session, signer) = if args.peek().is_some_and(|a| a == "--session") {
        args.next();
        let (permit, signer) = session::receive_key(&mut args)?;
        (Some(Box::new(permit)), Arc::new(signer))
    } else {
        let signer = match agent::signing_key()? {
            Some(key) => key,
            None => Arc::new(key::load(&trusted(&auth)?.0.device)?),
        };
        (None, signer)
    };
    let channel = Channel { target, helper: helper.filter(|s: &String| !s.is_empty()), args: args.collect(), session };
    *transport_status = channel
        .args
        .first()
        .is_some_and(|s| matches!(s.as_str(), "follow" | "probe" | "inventory" | "managed-inventory"));
    let until = Instant::now() + TIMEOUT;
    let mut selected = 0;
    let (_, _, io) = negotiate(&state, &device, Some(&channel.target), &signer, auth, Some(&channel), || {
        let (mut socket, index) = routes::dial(&routes, &device, &channel.target, until)?;
        selected = index;
        socket.set_nodelay(true)?;
        if routes[index].relay() {
            relay::join(&mut socket, &device, until).context("private relay unavailable")?;
        }
        let (mut io, binding) = tls::connect(socket, &device, until)?;
        io.sock.measure(&state, &channel.target, &device, routes[index].relay());
        Ok((io, binding))
    })?;
    let mut io = io.context("no worker confirmation")?;
    let launch = routes::record(&state, &channel, selected, &routes)?;
    io.write_all(b"XT1")?;
    io.flush()?;
    if launch {
        io.sock.launch();
    }
    stream::client(io)
}

pub(crate) fn client() -> i32 {
    let mut transport_status = false;
    connect(&mut transport_status).unwrap_or_else(|e| {
        eprintln!("xt: direct worker: {e:#}");
        // Distinguish refusal/setup failure from a temporary capacity
        // shortage. Command completion always requires a worker receipt.
        if e.downcast_ref::<io::Error>().is_some_and(|err| {
            matches!(
                err.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            )
        }) {
            // Probes distinguish unreachable peers from policy refusals.
            // Only transcript readers can resume at a known byte offset.
            if transport_status { 255 } else { 125 }
        } else {
            worker_queue::POLICY_ERROR
        }
    })
}
