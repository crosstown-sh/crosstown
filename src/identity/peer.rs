//! One signed request per pinned peer connection. The transport authenticates
//! the receiving device. The caller signs the TLS binding, destination, admin,
//! membership evidence and exact operation. No unsigned local mode here.
pub(crate) mod direct;
mod discovery;
pub(crate) mod relay;
pub(crate) mod service;
pub(crate) mod ssh;
mod tls;

use super::{Authority, Pin, Roster, agent, hex, key, update, verify, verifying_key};
use crate::{
    config::{self, Config},
    signals::Signals,
    state::State,
};
use anyhow::{Context, Result, bail, ensure};
use ring::signature::Ed25519KeyPair;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const DOMAIN: &str = "crosstown/peer-request/v1";
const LIMIT: usize = 160 * 1024;
const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CLIENTS: usize = 16;
const MAX_CHANNELS: usize = 128;

#[derive(clap::Args)]
pub(crate) struct Peer {
    /// Public key of the paired device, from xt device status
    device: String,
    /// Private IP address and port of its xtd peer listener
    #[arg(long)]
    address: SocketAddr,
    /// Also check this local target on the other device
    #[arg(long)]
    target: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(clap::Parser)]
#[command(name = "xtd peer", about = "Exchange signed rosters, offer capacity or serve an explicitly trusted worker")]
struct Serve {
    /// Explicit loopback, private or shared address. Use port zero for a free port
    #[arg(long, required_unless_present = "relay")]
    listen: Option<SocketAddr>,
    /// Dial out to this private relay, optionally alongside --listen
    #[arg(long, requires = "worker_dir")]
    relay: Option<SocketAddr>,
    /// Answer signed LAN discovery on the private IPv4 listener's interface
    #[arg(long, requires_all = ["worker_dir", "listen"])]
    discover: bool,
    /// Expose capacity for this local target only
    #[arg(long)]
    target: Option<String>,
    /// Allow current signed agents granted this target to read its capacity
    #[arg(long, requires = "target")]
    allow_agents: bool,
    /// Enable native jobs under this account in a private signed worker directory
    #[arg(long, requires = "allow_key", conflicts_with = "target")]
    worker_dir: Option<std::path::PathBuf>,
    /// Exact roster key trusted with this worker account. Repeat for each caller
    #[arg(long, requires = "worker_dir")]
    allow_key: Vec<String>,
}

pub(crate) fn private(address: SocketAddr) -> bool {
    super::pair::local(address)
        || matches!(address.ip(),std::net::IpAddr::V4(ip) if ip.octets()[0]==100 && (64..128).contains(&ip.octets()[1]))
}

fn send(io: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= LIMIT, "peer message too large");
    io.write_all(&(bytes.len() as u32).to_be_bytes())?;
    io.write_all(&bytes)?;
    io.flush()?;
    Ok(())
}
fn receive<T: DeserializeOwned>(io: &mut impl Read) -> Result<T> {
    let mut len = [0; 4];
    io.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    ensure!((1..=LIMIT).contains(&n), "invalid peer frame");
    let mut bytes = vec![0; n];
    io.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Sync {},
    Probe { target: String },
    Worker { channel: direct::Channel },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case", deny_unknown_fields)]
enum Membership {
    Device { roster: Roster },
    Agent { revision: u64, proof: String },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    caller: String,
    recipient: String,
    admin: String,
    membership: Membership,
    operation: Operation,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    request: Request,
    signature: String,
}

impl Request {
    fn payload(&self, session: &str) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(DOMAIN, session, serde_json::to_value(self)?))?)
    }

    fn signing_key(&self) -> &str {
        if let Operation::Worker { channel } = &self.operation
            && let Some(permit) = &channel.session
        {
            &permit.public
        } else {
            &self.caller
        }
    }

    fn sign(self, session: &str, signer: &Ed25519KeyPair) -> Result<Signed> {
        ensure!(key::public(signer) == self.signing_key(), "wrong peer signing key");
        let signature = hex(signer.sign(&self.payload(session)?).as_ref());
        Ok(Signed { request: self, signature })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Current { revision: u64, proof: String, capacity: Option<Capacity> },
    Refresh { roster: Roster },
    Refused {},
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Capacity {
    target: String,
    tags: Vec<String>,
    slots: u32,
    free: u32,
    held: bool,
    sampled_at: u64,
    os: String,
    arch: String,
    cpus: usize,
    free_memory_bytes: Option<u64>,
    free_disk_bytes: u64,
}

struct Offered {
    name: String,
    slots: u32,
    tags: Vec<String>,
    allow_agents: bool,
}

impl Offered {
    fn from_config(cfg: &Config, name: &str, allow_agents: bool) -> Result<Self> {
        let target = cfg.target(name)?;
        ensure!(target.in_place(), "only a local target can be offered by this device");
        Ok(Self { name: name.into(), slots: target.capacity(), tags: target.all_tags(), allow_agents })
    }
    fn read(&self, state: &State) -> Result<Capacity> {
        let reading = crate::capacity::read(&state.root, vec![])?;
        let free = state.free_slots(&self.name, self.slots)?.len() as u32;
        Ok(Capacity {
            target: self.name.clone(),
            tags: self.tags.clone(),
            slots: self.slots,
            free,
            held: state.hold_reason(&self.name).is_some(),
            sampled_at: reading.sampled_at,
            os: reading.os,
            arch: reading.arch,
            cpus: reading.cpus,
            free_memory_bytes: reading.free_memory_bytes,
            free_disk_bytes: reading.free_disk_bytes,
        })
    }
}

fn trusted(auth: &Authority) -> Result<(&Pin, &Roster)> {
    let (p, r) = auth.current.as_ref().context("pair this device first with xt pair")?;
    ensure!(r.devices.contains(&p.device), "this device has been revoked");
    Ok((p, r))
}

// Both sides serialise updates with pairing, import and grant changes. Keep
// the highest verified revision in memory across connections on the server.
fn advance(authority: &mut Authority, newer: Roster) -> Result<()> {
    let (pin, _) = trusted(authority)?;
    update(&authority.root, pin, &newer)?;
    authority.current = Some((pin.clone(), newer));
    Ok(())
}

struct Server {
    state: State,
    authority: Mutex<Authority>,
    offered: Option<Offered>,
    worker: Option<direct::Worker>,
    config: Arc<rustls::ServerConfig>,
}

impl Server {
    fn new(state: State, auth: Authority, signer: Arc<Ed25519KeyPair>, offered: Option<Offered>) -> Result<Self> {
        ensure!(key::public(&signer) == trusted(&auth)?.0.device, "wrong server device key");
        Ok(Self { state, authority: Mutex::new(auth), offered, worker: None, config: tls::server(signer)? })
    }

    fn answer(&self, signed: Signed, session: &str) -> Result<Reply> {
        let req = signed.request;
        ensure!(req.version == 1, "wrong peer version");
        verify(req.signing_key(), &req.payload(session)?, &signed.signature)?;
        let mut auth = self.authority.lock().map_err(|_| anyhow::anyhow!("peer unavailable"))?;
        let guard = self.state.try_lock("identity.lock")?.context("roster busy")?;
        auth.refresh()?;
        let (pin, current) = trusted(&auth)?;
        ensure!(
            req.admin == pin.admin && req.recipient == pin.device && req.caller != pin.device,
            "wrong peer destination"
        );
        let mut offered = None;
        let agent_target = match &req.operation {
            Operation::Sync {} => None,
            Operation::Probe { target } => {
                let offer = self.offered.as_ref().filter(|o| &o.name == target).context("target not offered")?;
                offered = Some(offer);
                offer.allow_agents.then_some(target)
            }
            Operation::Worker { channel } => {
                let worker = self.worker.as_ref().context("worker access disabled")?;
                ensure!(
                    channel.session.is_none() || matches!(req.membership, Membership::Agent { .. }),
                    "only agents delegate terminal channels"
                );
                worker.check(&self.state, &req.caller, channel)?.then_some(&channel.target)
            }
        };
        let mut changed = false;
        match req.membership {
            Membership::Device { roster } => {
                roster.check(&pin.admin)?;
                ensure!(
                    roster.devices.contains(&req.caller) && roster.devices.contains(&pin.device),
                    "invalid device membership"
                );
                if roster.revision < current.revision {
                    ensure!(current.devices.contains(&req.caller), "revoked caller");
                    // No operation from a stale roster is admitted. Send only
                    // the correction to a still-authorised member.
                    return Ok(Reply::Refresh { roster: current.clone() });
                }
                if roster.revision == current.revision {
                    ensure!(roster == *current, "conflicting roster");
                } else {
                    advance(&mut auth, roster)?;
                    changed = true;
                }
            }
            Membership::Agent { revision, proof } => {
                let target = agent_target.context("member required")?;
                ensure!(current.revision == revision && current.signature == proof, "agent needs a current roster");
                ensure!(current.active(&req.caller).is_some_and(|g| g.allows(target)), "agent target refused");
                if let Operation::Worker { channel } = &req.operation
                    && let Some(permit) = &channel.session
                {
                    permit.check(&auth, &req.caller, channel)?;
                }
            }
        }
        let (_, current) = trusted(&auth)?;
        let revision = current.revision;
        let proof = current.signature.clone();
        drop(guard);
        drop(auth);
        // A one-shot worker can name another enrolled state directory
        // in queue.toml. Never use our default config to release its jobs.
        if changed && self.state.root == State::path() {
            crate::lease::retire_revoked(&self.state);
        }
        let capacity = offered.map(|o| o.read(&self.state)).transpose()?;
        // Recheck after sampling, including expiry while the probe ran.
        let mut auth = self.authority.lock().map_err(|_| anyhow::anyhow!("peer unavailable"))?;
        auth.refresh()?;
        ensure!(trusted(&auth)?.1.revision == revision && auth.permits(&req.caller), "membership changed");
        Ok(Reply::Current { revision, proof, capacity })
    }

    // One admission loop for both paths. An additional route must never
    // double the worker's channel, handshake or queue limits.
    fn listen(
        &self,
        listener: Option<TcpListener>,
        relay: Option<&std::sync::mpsc::Receiver<TcpStream>>,
        stopping: impl Fn() -> bool,
    ) -> Result<()> {
        if let Some(listener) = &listener {
            listener.set_nonblocking(true)?;
        }
        let opening = Arc::new(());
        thread::scope(|scope| {
            let mut clients: Vec<thread::ScopedJoinHandle<'_, ()>> = vec![];
            let mut prefer_relay = false;
            while !stopping() {
                clients.retain(|c| !c.is_finished());
                if Arc::strong_count(&opening) > MAX_CLIENTS || clients.len() >= MAX_CHANNELS {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let mut accepted = false;
                for relayed in [prefer_relay, !prefer_relay] {
                    let socket = if relayed {
                        let Some(rx) = relay else { continue };
                        let mut socket = match rx.try_recv() {
                            Ok(socket) => socket,
                            Err(std::sync::mpsc::TryRecvError::Empty) => continue,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => bail!("outbound worker stopped"),
                        };
                        if socket.write_all(b"+").is_err() {
                            continue;
                        }
                        socket
                    } else {
                        let Some(listener) = &listener else { continue };
                        match listener.accept() {
                            Ok((socket, addr)) if private(addr) => socket,
                            Ok(_) => continue,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                            Err(e) => return Err(e.into()),
                        }
                    };
                    let permit = opening.clone();
                    clients.push(thread::Builder::new().spawn_scoped(scope, move || {
                        if let Err(_error) = self.accept_peer(socket, permit, relayed) {
                            #[cfg(test)]
                            eprintln!("peer test server: {_error:#}");
                        }
                    })?);
                    prefer_relay = !relayed;
                    accepted = true;
                    break;
                }
                if !accepted {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            drop(listener);
            Ok(())
        })
    }

    fn accept_peer(&self, socket: TcpStream, opening: Arc<()>, relayed: bool) -> Result<()> {
        socket.set_nodelay(true)?;
        let (mut io, session) = tls::accept(socket, self.config.clone(), Instant::now() + TIMEOUT)?;
        let signed: Signed = receive(&mut io)?;
        let worker_request = match &signed.request.operation {
            Operation::Worker { channel } => Some((signed.request.caller.clone(), channel.clone())),
            _ => None,
        };
        let answer = self.answer(signed, &session);
        #[cfg(test)]
        if let Err(err) = &answer {
            eprintln!("peer test refusal: {err:#}");
        }
        let reply = answer.unwrap_or(Reply::Refused {});
        send(&mut io, &reply)?;
        if let (Some((caller, channel)), Reply::Current { revision, .. }) = (worker_request, reply) {
            drop(opening);
            self.worker.as_ref().context("missing worker")?.start(self, io, &caller, &channel, revision, relayed)?;
        }
        Ok(())
    }
}

pub(crate) fn serve() -> Result<i32> {
    use clap::Parser;
    let options = Serve::parse_from(std::env::args_os().skip(1));
    ensure!(!agent::present(), "agent credentials cannot serve a peer");
    if let Some(addr) = options.listen {
        ensure!(private(addr), "bind a specific private or loopback address");
    }
    if let Some(addr) = options.relay {
        ensure!(private(addr) && addr.port() != 0, "use a private relay address and port");
    }
    let offered = options
        .target
        .as_deref()
        .map(|name| Offered::from_config(&Config::load()?, name, options.allow_agents))
        .transpose()?;
    let signals = Signals::install()?;
    let state = State::open()?;
    let auth = Authority::open(&state)?;
    let device = trusted(&auth)?.0.device.clone();
    let signer = Arc::new(key::load(&device)?);
    let mut server = Server::new(state, auth, signer.clone(), offered)?;
    let listener = options.listen.map(TcpListener::bind).transpose()?;
    let mut discovery = None;
    if let Some(dir) = options.worker_dir {
        server.worker =
            Some(direct::Worker::open(&server.state, dir.clone(), options.allow_key, std::env::current_exe()?)?);
        if options.discover {
            let (target, ..) = crate::worker_queue::direct_policy(&dir, &server.state)?;
            let addr = listener.as_ref().context("discovery requires --listen")?.local_addr()?;
            discovery = Some(discovery::Responder::open(addr, &device, &target)?);
        }
        eprintln!(
            "xtd: allowed keys can run commands as this account. Use a dedicated worker account for trusted devices."
        );
    }
    if let Some(listener) = &listener {
        println!("{} {}", listener.local_addr()?, device);
    }
    let stopping = || signals.stop().is_some();
    discovery::while_serving(discovery, &signer, || {
        if let Some(addr) = options.relay {
            println!("relay://{addr} {device}");
            relay::offer(&server, &signer, addr, listener, stopping)
        } else {
            server.listen(listener, None, stopping)
        }
    })?;
    Ok(0)
}

fn request(auth: &Authority, caller: String, device: &str, target: Option<&str>) -> Result<Request> {
    let (pin, roster) = trusted(auth)?;
    ensure!(device != pin.device && roster.devices.iter().any(|id| id == device), "peer is not another trusted device");
    let membership = if caller == pin.device {
        Membership::Device { roster: roster.clone() }
    } else {
        let target = target.context("agents can only probe a granted target")?;
        ensure!(roster.active(&caller).is_some_and(|g| g.allows(target)), "agent grant does not allow this peer probe");
        Membership::Agent { revision: roster.revision, proof: roster.signature.clone() }
    };
    let operation = match target {
        Some(name) => {
            ensure!(config::valid_name(name), "invalid target name");
            Operation::Probe { target: name.into() }
        }
        None => Operation::Sync {},
    };
    Ok(Request { version: 1, caller, recipient: device.into(), admin: pin.admin.clone(), membership, operation })
}

fn exchange(state: &State, peer: &Peer, signer: &Ed25519KeyPair, auth: Authority) -> Result<(u64, Option<Capacity>)> {
    ensure!(private(peer.address) && peer.address.port() != 0, "use a private or loopback peer address with a port");
    let until = Instant::now() + TIMEOUT;
    exchange_over(state, &peer.device, peer.target.as_deref(), signer, auth, || {
        let socket = TcpStream::connect_timeout(
            &peer.address,
            until.checked_duration_since(Instant::now()).context("peer timeout")?,
        )?;
        tls::connect(socket, &peer.device, until)
    })
}

fn exchange_over<T: Read + Write>(
    state: &State,
    device: &str,
    target: Option<&str>,
    signer: &Ed25519KeyPair,
    auth: Authority,
    connect: impl FnMut() -> Result<(T, String)>,
) -> Result<(u64, Option<Capacity>)> {
    let (revision, capacity, _) = negotiate(state, device, target, signer, auth, None, connect)?;
    Ok((revision, capacity))
}

// Only retry after an authenticated correction. The server never opens
// a worker channel until the client confirms the accepted revision.
fn negotiate<T: Read + Write>(
    state: &State,
    device: &str,
    target: Option<&str>,
    signer: &Ed25519KeyPair,
    mut auth: Authority,
    worker: Option<&direct::Channel>,
    mut connect: impl FnMut() -> Result<(T, String)>,
) -> Result<(u64, Option<Capacity>, Option<T>)> {
    for attempt in 0..2 {
        let caller = worker.and_then(|c| c.session.as_ref()).map_or_else(|| key::public(signer), |p| p.agent.clone());
        let mut req = request(&auth, caller.clone(), device, target)?;
        if let Some(channel) = worker {
            req.operation = Operation::Worker { channel: channel.clone() };
        }
        let is_member = matches!(req.membership, Membership::Device { .. });
        let (_, old) = trusted(&auth)?;
        let revision = old.revision;
        let (mut io, session) = connect()?;
        auth.refresh()?;
        ensure!(trusted(&auth)?.1.revision == revision, "local roster changed, check xt device status");
        send(&mut io, &req.sign(&session, signer)?)?;
        let reply = receive::<Reply>(&mut io).context("peer did not confirm the request")?;
        // A current worker reply needs only an atomic, verified roster
        // read. Take the writer lock before accepting any correction.
        let guard = if worker.is_some() && matches!(reply, Reply::Current { .. }) {
            None
        } else {
            Some(state.try_lock("identity.lock")?.context("roster busy")?)
        };
        auth.refresh()?;
        let (pin, current) = trusted(&auth)?;
        ensure!(current.revision == revision && auth.permits(&caller), "local membership changed");
        match reply {
            Reply::Refused {} => {
                bail!("peer refused the request, check xt device status on both machines, the target and allowed keys")
            }
            Reply::Current { revision: accepted, proof, capacity } => {
                ensure!(revision == accepted && current.signature == proof, "peer failed to confirm this roster");
                let expected = if worker.is_some() { None } else { target };
                ensure!(capacity.as_ref().map(|c| c.target.as_str()) == expected, "peer replied for another target");
                if let Some(c) = &capacity {
                    ensure!(c.free <= c.slots && c.slots > 0 && c.cpus > 0, "invalid peer capacity");
                    ensure!(
                        c.tags.iter().chain([&c.os, &c.arch]).all(|s| !s.contains(char::is_control)),
                        "invalid peer label"
                    );
                }
                return Ok((revision, capacity, Some(io)));
            }
            Reply::Refresh { roster } => {
                ensure!(is_member && attempt == 0, "unexpected roster update");
                ensure!(
                    roster.revision > revision
                        && roster.devices.contains(&pin.device)
                        && roster.devices.iter().any(|id| id == device),
                    "untrusted roster correction"
                );
                let next = roster.revision;
                advance(&mut auth, roster)?;
                drop(guard);
                crate::lease::retire_revoked(state);
                if target.is_none() {
                    return Ok((next, None, None));
                }
            }
        }
    }
    bail!("peer roster changed twice, check xt device status")
}

fn report(peer: &Peer, revision: u64, capacity: Option<Capacity>) -> serde_json::Value {
    serde_json::json!({"version":1,"device":peer.device,"revision":revision.to_string(),"capacity":capacity})
}

impl super::pair::Vault {
    pub(crate) fn check_peer(
        &self,
        state: &State,
        admin: &str,
        revision: &str,
        address: SocketAddr,
        device: String,
        target: Option<String>,
    ) -> Result<serde_json::Value> {
        let peer = Peer { device, address, target, json: true };
        let auth = Authority::open(state)?;
        let (pin, roster) = trusted(&auth)?;
        ensure!(
            !agent::present() && pin.admin == admin && roster.revision.to_string() == revision,
            "stale device list"
        );
        ensure!(peer.device != pin.device && roster.devices.contains(&peer.device), "unknown peer");
        let signer = self.load(&pin.device)?;
        let (revision, capacity) = exchange(state, &peer, &signer, auth)?;
        Ok(report(&peer, revision, capacity))
    }
}

#[cfg(test)]
pub(crate) fn test_peer(state: &State, vault: &super::pair::Vault, socket: TcpStream) -> Result<()> {
    let auth = Authority::open(state)?;
    let signer = vault.load(&trusted(&auth)?.0.device)?;
    let offered = Offered {
        name: "here".into(),
        slots: 3,
        tags: vec!["browser".into(), "toolchain:blue".into()],
        allow_agents: false,
    };
    let server = Server::new(State::at(state.root.clone())?, auth, Arc::new(signer), Some(offered))?;
    server.accept_peer(socket, Arc::new(()), false)
}

pub(crate) fn call(state: &State, peer: Peer) -> Result<i32> {
    verifying_key(&peer.device)?;
    ensure!(private(peer.address) && peer.address.port() != 0, "use a private or loopback peer address with a port");
    let auth = Authority::open(state)?;
    let (p, r) = trusted(&auth)?;
    ensure!(peer.device != p.device && r.devices.contains(&peer.device), "check the paired key with xt device status");
    let signer = match agent::signing_key()? {
        Some(s) => {
            ensure!(auth.grant(&key::public(&s)).is_some(), "agent key is missing, expired or revoked");
            s
        }
        None => Arc::new(key::load(&p.device)?),
    };
    let (revision, capacity) = exchange(state, &peer, &signer, auth)?;
    if peer.json {
        println!("{}", report(&peer, revision, capacity));
    } else {
        println!("{}  roster revision {revision}", peer.device);
        if let Some(c) = capacity {
            println!(
                "{}  {}/{} free slots  {} CPUs  {} {}  {}{}",
                c.target,
                c.free,
                c.slots,
                c.cpus,
                c.os,
                c.arch,
                c.tags.join(" "),
                if c.held { " (held)" } else { "" }
            );
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
