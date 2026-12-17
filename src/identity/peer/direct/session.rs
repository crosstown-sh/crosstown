//! A detached agent can open channels for one leased terminal. Its
//! ephemeral key never signs a launch or a reservation. The initiating
//! client separately approves the exact terminal frame on its startup pipe.
use super::*;
use crate::{identity::worker, lease::Lease, time};
use std::{
    os::{fd::AsRawFd, unix::process::CommandExt},
    sync::OnceLock,
};
use zeroize::Zeroizing;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::identity::peer) struct Permit {
    pub agent: String,
    pub public: String,
    pub helper: String,
    pub workspace: String,
    pub slot: u32,
    pub lease: String,
    pub run: String,
    pub commit: String,
    pub expires_us: u64,
    pub signature: String,
}

impl Permit {
    fn new(lease: &Lease, run: &str, public: String) -> Result<Self> {
        let ssh = lease.ssh.as_ref().context("missing terminal worker")?;
        verifying_key(&public)?;
        Ok(Self {
            agent: lease.principal.as_ref().context("missing agent")?.key.clone(),
            public,
            helper: ssh.helper.clone(),
            workspace: lease.workspace.clone(),
            slot: lease.slot,
            lease: lease.id.clone(),
            run: run.into(),
            commit: if lease.no_source {
                "none".into()
            } else {
                ssh.snapshot.as_ref().context("missing lease checkout")?.commit.clone()
            },
            expires_us: lease.expires_us,
            signature: String::new(),
        })
    }

    pub(in crate::identity::peer) fn operation(&self) -> serde_json::Value {
        serde_json::json!([
            "session-v1",
            self.public,
            self.helper,
            self.workspace,
            self.slot,
            self.lease,
            self.run,
            self.commit,
            self.expires_us
        ])
    }

    pub(in crate::identity::peer) fn check(&self, auth: &Authority, caller: &str, channel: &Channel) -> Result<()> {
        let (pin, roster) = trusted(auth)?;
        let grant = roster.active(caller).context("session requires a current agent")?;
        ensure!(
            self.agent == caller
                && channel.helper.as_ref() == Some(&self.helper)
                && self.expires_us <= grant.expires.saturating_mul(1_000_000),
            "wrong terminal grant"
        );
        let [action, root, rest @ ..] = &channel.args[..] else { bail!("missing terminal operation") };
        let binding = worker::binding(auth, caller, &pin.device, &channel.target)?;
        binding.verify(Path::new(root), &self.operation(), &self.signature)?;
        // Permit bounded cleanup after the lease deadline, never another
        // launch. A revoked or expired agent cannot use the grace period.
        let grace = match action.as_str() {
            "release" | "cancel" | "status" | "terminal-ack" | "unpin" => 60_000_000,
            _ => 0,
        };
        ensure!(time::now_us() < self.expires_us.saturating_add(grace), "session permit expired");
        let own = |ws: &str, n: &str, id: &str| ws == self.workspace && n == self.slot.to_string() && id == self.run;
        // Worker::check enforces the argument grammar and fixed worker root.
        let allowed = match (action.as_str(), rest) {
            ("probe" | "inventory" | "managed-inventory", _) => true,
            ("base", [ws]) => self.commit != "none" && ws == &self.workspace,
            ("pack" | "unpin", [ws, id, commit]) => {
                self.commit != "none" && ws == &self.workspace && id == &self.run && commit == &self.commit
            }
            ("release", [ws, n, id]) => ws == &self.workspace && n == &self.slot.to_string() && id == &self.lease,
            ("terminal" | "status" | "cancel" | "terminal-ack", [ws, n, id]) | ("port" | "follow", [ws, n, id, _]) => {
                own(ws, n, id)
            }
            _ => false,
        };
        ensure!(allowed, "channel outside the delegated terminal");
        Ok(())
    }
}

pub(crate) fn validate_shares(state: &State, keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let auth = Authority::open(state)?;
    let (_, roster) = trusted(&auth)?;
    ensure!(keys.len() <= 32, "at most 32 shared devices");
    for (i, key) in keys.iter().enumerate() {
        ensure!(roster.devices.contains(key), "share requires a paired device public key");
        ensure!(!keys[..i].contains(key), "duplicate shared device");
    }
    Ok(())
}

struct Owner {
    permit: Permit,
    seed: Zeroizing<[u8; 32]>,
}
static OWNER: OnceLock<Owner> = OnceLock::new();

pub(super) fn helper() -> Option<&'static str> {
    OWNER.get().map(|o| o.permit.helper.as_str())
}

pub(super) fn active() -> bool {
    OWNER.get().is_some()
}

// The child has reserved its run ID before it needs to inspect the worker.
pub(crate) fn begin(lease: &Lease, run: &str) -> Result<()> {
    ensure!(run.len() == 22 && lease.session.is_some(), "invalid terminal run");
    let seed = Zeroizing::new(key::random()?);
    let mut permit = Permit::new(lease, run, key::public(&key::pair(seed.as_slice())?))?;
    let mut out = io::stdout().lock();
    write!(out, "{run}{}", permit.public)?;
    out.flush()?;
    let mut signature = [0; 128];
    io::stdin().lock().read_exact(&mut signature)?;
    permit.signature = std::str::from_utf8(&signature)?.into();
    ensure!(OWNER.set(Owner { permit, seed }).is_ok(), "terminal already delegated");
    Ok(())
}

// The parent approves just the child it started. The separate launch
// signature is still required, even for a valid permit.
pub(crate) fn approve(
    state: &State,
    t: &Target,
    lease: &Lease,
    child: &mut std::process::Child,
    command: &[String],
) -> Result<()> {
    let mut bytes = [0; 86];
    child.stdout.as_mut().context("missing session pipe")?.read_exact(&mut bytes)?;
    let run = std::str::from_utf8(&bytes[..22])?;
    ensure!(name(run), "invalid terminal run");
    let m = state.read_meta(run)?;
    ensure!(
        m.pid == child.id()
            && m.lease.as_ref() == Some(&lease.id)
            && m.demand.principal == lease.principal
            && m.command == crate::command::shell_line(command)
            && m.no_source == lease.no_source
            && m.workspace == lease.workspace
            && m.is_live(),
        "wrong terminal owner"
    );
    let permit = Permit::new(lease, run, std::str::from_utf8(&bytes[22..])?.into())?;
    let worker = t.worker_device.as_deref().context("missing terminal device")?;
    let work = t.work_dir.as_deref().context("missing terminal directory")?;
    let (caller, signature) = worker::sign(state, worker, &lease.target, Path::new(work), &permit.operation())?;
    ensure!(caller == permit.agent, "wrong terminal signer");
    child.stdin.as_mut().context("missing session pipe")?.write_all(signature.as_bytes())?;
    Ok(())
}

// Send the seed only to the local transport subprocess over an anonymous
// pipe. stdin/stdout carry the job's stream, including arbitrary binary data.
pub(super) fn pass(cmd: &mut Command) -> Result<()> {
    let owner = OWNER.get().context("missing session credential")?;
    let (pipe, mut writer) = io::pipe()?;
    writer.write_all(owner.seed.as_slice())?;
    let fd = pipe.as_raw_fd();
    ensure!(fd >= 3, "invalid session pipe");
    cmd.arg("--session").arg(fd.to_string()).arg(serde_json::to_string(&owner.permit)?);
    // SAFETY: the closure owns the reader. Only the child clears
    // close-on-exec, and fcntl is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(pipe.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

pub(super) fn receive_key(args: &mut impl Iterator<Item = String>) -> Result<(Permit, Ed25519KeyPair)> {
    let fd: i32 = args.next().context("missing session pipe")?.parse()?;
    ensure!(fd >= 3 && !agent::present(), "wrong session credentials");
    let permit: Permit = serde_json::from_str(&args.next().context("missing session permit")?)?;
    let mut seed = Zeroizing::new([0u8; 32]);
    // SAFETY: read into a fixed buffer and check the count. This is a
    // one-shot client. Never assume ownership of a user-supplied fd.
    let count = unsafe { libc::read(fd, seed.as_mut_ptr().cast(), seed.len()) };
    ensure!(count == 32, "incomplete session key");
    let signer = key::pair(seed.as_slice())?;
    ensure!(permit.public == key::public(&signer), "terminal key mismatch");
    Ok((permit, signer))
}
