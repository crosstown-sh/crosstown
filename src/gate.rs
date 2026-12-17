//! Per-user local admission service. Optional sharing uses ephemeral keys and a bounded output relay.
//! The client keeps ownership of its streams, arguments, environment and
//! slot lock. Losing the service after submission never authorises a retry.
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::fd::AsRawFd,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt},
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    config::Config,
    identity::{Authority, Envelope, Signer, Verifier},
    merge,
    signals::Signals,
    state::{RunState, State},
};

pub(crate) mod service;

const VERSION: u8 = 2;
const FRAME: usize = 1024;
const IDLE: u64 = 30 * 60;
const DEADLINE: Duration = Duration::from_secs(3);
const MAX_CLIENTS: usize = 512;

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Wait { run: String, key: Option<String> },
    Publish { run: String },
    Status,
    Stop,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Welcome { version: u8, pid: u32, config: String, salt: String, challenge: String, enrolled: bool },
    Joined { run: String, leader: String },
    Publishing,
    Ready { run: String },
    Probe { run: String },
    Status { pid: u32, waiting: usize, clients: usize, idle_seconds: u64 },
    Stopped,
    Error { message: String },
}

fn decode_request(frame: &[u8]) -> Result<Option<Envelope<Request>>> {
    ensure!(frame.len() <= FRAME, "request too large");
    if frame.last() != Some(&b'\n') {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(frame)?))
}

#[test]
fn parser_trial_local_frames() {
    let seed =
        b"{\"device\":\"test\",\"sequence\":1,\"request\":{\"op\":\"wait\",\"run\":\"test\"},\"signature\":\"test\"}\n";
    crate::parser_trials::exercise(seed, |bytes| {
        let decoded = decode_request(bytes);
        if bytes.len() > FRAME {
            assert!(decoded.is_err());
        } else if !bytes.ends_with(b"\n") {
            assert!(matches!(decoded, Ok(None)));
        }
        if let Ok(Some(envelope)) = decoded {
            let canonical = serde_json::to_vec(&envelope).unwrap();
            let again: Envelope<Request> = serde_json::from_slice(&canonical).unwrap();
            assert_eq!(serde_json::to_vec(&again).unwrap(), canonical);
            return true;
        }
        false
    });
}

fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn hash(path: &Path) -> String {
    ring::digest::digest(&ring::digest::SHA256, path.as_os_str().as_bytes()).as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn endpoint(state: &State) -> Result<PathBuf> {
    named_endpoint(state, "gate")
}

pub(crate) fn named_endpoint(state: &State, name: &str) -> Result<PathBuf> {
    let root = state.root.canonicalize()?;
    let mut dir = root.join("daemon");
    // sockaddr_un.sun_path is only 104 bytes on Darwin. Use an owned
    // short directory when a sandbox or XDG path is too deep.
    if dir.as_os_str().as_bytes().len() + name.len() + 2 >= 104 {
        dir = PathBuf::from(format!("/tmp/xt-{}-{}", uid(), hash(&root)));
    }
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let m = dir.symlink_metadata()?;
    ensure!(m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0, "unsafe xtd socket directory {}", dir.display());
    Ok(dir.join(name))
}

#[cfg(target_os = "macos")]
pub(crate) fn peer(socket: &UnixStream) -> Result<u32> {
    let fd = socket.as_raw_fd();
    let (mut user, mut group, mut pid) = (0, 0, 0i32);
    let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
    // SAFETY: all three outputs are writable and the descriptor lives for the call.
    unsafe {
        if libc::getpeereid(fd, &mut user, &mut group) != 0
            || libc::getsockopt(fd, libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&raw mut pid).cast(), &mut len) != 0
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    ensure!(user == uid() && pid > 0, "unexpected local peer");
    Ok(pid as u32)
}

#[cfg(target_os = "linux")]
pub(crate) fn peer(socket: &UnixStream) -> Result<u32> {
    // SAFETY: getsockopt fills a correctly sized ucred on this connected Unix stream.
    let cred = unsafe {
        let mut cred = std::mem::zeroed::<libc::ucred>();
        let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
        if libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len)
            != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        cred
    };
    ensure!(cred.uid == uid() && cred.pid > 0, "unexpected local peer");
    Ok(cred.pid as u32)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn peer(_: &UnixStream) -> Result<u32> {
    bail!("local peer credentials unavailable")
}

pub(crate) fn detach(start: &mut Command) -> Result<()> {
    // A long-lived daemon must not hold open jobserver or shell
    // pipes inherited by the CLI. Enumerate before forking, and
    // leave the parent's descriptors unchanged for the real tool.
    let directory = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
    let descriptors: Vec<i32> = fs::read_dir(directory)?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    // SAFETY: fcntl and setsid are async-signal-safe. The descriptor
    // list was allocated before fork and is only borrowed here.
    unsafe {
        start.pre_exec(move || {
            for &fd in &descriptors {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

pub fn executable() -> Result<PathBuf> {
    let path = env::current_exe()?.canonicalize()?.with_file_name("xtd");
    ensure!(path.is_file(), "xtd is missing beside xt");
    Ok(path)
}

fn send(socket: &mut UnixStream, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() < FRAME, "oversized xtd message");
    bytes.push(b'\n');
    socket.write_all(&bytes)?;
    Ok(())
}

fn receive(stream: &mut BufReader<UnixStream>) -> Result<Reply> {
    let mut data = Vec::new();
    stream.take(FRAME as u64).read_until(b'\n', &mut data)?;
    ensure!(data.last() == Some(&b'\n'), "lost or incomplete reply from xtd");
    let reply = serde_json::from_slice(&data)?;
    match reply {
        Reply::Error { message } => bail!("xtd: {message}"),
        _ => Ok(reply),
    }
}

pub enum Admission {
    Probe,
    Ready,
    Join(String),
    Cancelled,
}

pub struct Session {
    root: PathBuf,
    enrolled: bool,
    signer: Option<Signer>,
    challenge: String,
    stream: BufReader<UnixStream>,
    config: String,
    pub salt: String,
    pub key: Option<String>,
}

impl Session {
    fn open(path: &Path, state: &State) -> Result<Self> {
        let socket = UnixStream::connect(path)?;
        socket.set_read_timeout(Some(DEADLINE))?;
        socket.set_write_timeout(Some(DEADLINE))?;
        let server = peer(&socket)?;
        let mut stream = BufReader::new(socket);
        let Reply::Welcome { version, pid, config, salt, challenge, enrolled } = receive(&mut stream)? else {
            bail!("invalid xtd greeting")
        };
        ensure!(pid == server && version == VERSION, "unexpected xtd identity or protocol");
        Ok(Self { stream, config, salt, key: None, root: state.root.clone(), signer: None, challenge, enrolled })
    }

    fn request(&mut self, request: Request) -> Result<()> {
        if self.signer.is_none() {
            self.signer = Some(Signer::local(&self.root, self.enrolled)?);
        }
        let signed = self.signer.as_mut().context("no local signing key")?.sign(request, &self.challenge)?;
        send(self.stream.get_mut(), &signed)
    }

    pub fn publish(&mut self, id: &str) -> Option<merge::Publisher> {
        self.key.as_ref()?;
        self.request(Request::Publish { run: id.into() }).ok()?;
        if !matches!(receive(&mut self.stream), Ok(Reply::Publishing)) {
            return None;
        }
        Some(merge::Publisher::new(self.stream.get_ref().try_clone().ok()?))
    }

    pub fn follow(&mut self, signals: &Signals) -> Result<Option<i32>> {
        self.stream.get_ref().set_read_timeout(Some(Duration::from_millis(100)))?;
        merge::follow(&mut self.stream, signals)
    }

    pub fn wait(&mut self, id: &str, signals: &Signals) -> Result<Admission> {
        self.request(Request::Wait { run: id.into(), key: self.key.clone() })?;
        let mut p = libc::pollfd { fd: self.stream.get_ref().as_raw_fd(), events: libc::POLLIN, revents: 0 };
        loop {
            if signals.stop().is_some() {
                return Ok(Admission::Cancelled);
            }
            // SAFETY: the reader keeps this descriptor open and p is writable.
            let n = unsafe { libc::poll(&mut p, 1, 100) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            if n > 0 {
                let reply = receive(&mut self.stream)?;
                if signals.stop().is_some() {
                    return Ok(Admission::Cancelled);
                }
                return match reply {
                    Reply::Ready { run } if run == id => Ok(Admission::Ready),
                    Reply::Probe { run } if run == id => Ok(Admission::Probe),
                    Reply::Joined { run, leader } if run == id && self.key.is_some() => Ok(Admission::Join(leader)),
                    Reply::Error { message } => bail!("{message}"),
                    _ => bail!("wrong xtd admission reply"),
                };
            }
        }
    }
}

fn available(path: &Path, state: &State) -> Result<Option<Session>> {
    match Session::open(path, state) {
        Ok(s) => Ok(Some(s)),
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

pub fn connect(state: &State, cfg: &Config) -> Result<Session> {
    let exe = executable()?;
    let path = endpoint(state)?;
    let config = cfg.path.canonicalize()?;
    let end = Instant::now() + DEADLINE;
    let check = |s: Session| {
        ensure!(s.config == hash(&config), "a different config uses this xtd state directory");
        Ok(s)
    };
    loop {
        if let Some(s) = available(&path, state)? {
            return check(s);
        }
        ensure!(Instant::now() < end, "xtd startup timed out");
        if let Some(_lock) = state.try_lock("daemon-start.lock")? {
            if let Some(s) = available(&path, state)? {
                return check(s);
            }
            let mut start = Command::new(&exe);
            start
                .arg("serve")
                .current_dir("/")
                .env_clear()
                .env("XT_STATE_DIR", state.root.canonicalize()?)
                .env("XT_CONFIG", &config)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            detach(&mut start)?;
            let mut child = start.spawn().context("couldn't start xtd")?;
            loop {
                if let Some(s) = available(&path, state)? {
                    return check(s);
                }
                if let Some(status) = child.try_wait()? {
                    bail!("xtd startup failed ({status})");
                }
                ensure!(Instant::now() < end, "xtd startup timed out");
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

pub fn diagnose(state: &State, cfg: &Config) -> Result<()> {
    executable()?;
    let path = endpoint(state)?;
    let _ = crate::shims::local(cfg)?;
    println!("xtd socket: {} (allow local Unix socket connections to this path in the agent sandbox)", path.display());
    if let Some(s) = available(&path, state)? {
        ensure!(s.config == hash(&cfg.path.canonicalize()?), "xtd is using a different config");
        println!("xtd: running");
    } else {
        println!("xtd: stopped, starts on the next gated command");
    }
    Ok(())
}

pub fn control(state: &State, action: &str, json: bool) -> Result<i32> {
    let path = endpoint(state)?;
    let session = if action == "start" { Some(connect(state, &Config::load()?)?) } else { available(&path, state)? };
    let status = if let Some(mut s) = session {
        s.request(if action == "stop" { Request::Stop } else { Request::Status })?;
        let reply = receive(&mut s.stream)?;
        ensure!(matches!(reply, Reply::Stopped | Reply::Status { .. }), "invalid daemon reply");
        reply
    } else {
        Reply::Stopped
    };
    if json {
        println!("{}", serde_json::to_string(&status)?);
    } else if let Reply::Status { pid, waiting, clients, idle_seconds } = status {
        let mode = if idle_seconds == 0 { "persistent".to_string() } else { format!("idle timeout {idle_seconds}s") };
        println!("xtd running (pid {pid}, {clients} clients, {waiting} waiting, {mode})");
    } else {
        println!("xtd stopped");
    }
    Ok(0)
}

struct Peer {
    verifier: Verifier,
    socket: UnixStream,
    pid: u32,
    input: Vec<u8>,
    opened: Instant,
    run: Option<String>,
    waiting: bool,
    key: Option<String>,
    relay: Option<merge::Relay>,
    next_probe: Instant,
}

impl Peer {
    fn accept(mut socket: UnixStream, config: &str, salt: &str, enrolled: bool) -> Result<Self> {
        let pid = peer(&socket)?;
        socket.set_nonblocking(true)?;
        let verifier = Verifier::new()?;
        send(
            &mut socket,
            &Reply::Welcome {
                version: VERSION,
                pid: std::process::id(),
                config: config.into(),
                salt: salt.into(),
                challenge: verifier.challenge.clone(),
                enrolled,
            },
        )?;
        Ok(Self {
            verifier,
            socket,
            pid,
            input: Vec::new(),
            opened: Instant::now(),
            run: None,
            waiting: false,
            key: None,
            relay: None,
            next_probe: Instant::now(),
        })
    }

    fn read(&mut self) -> Result<Option<Envelope<Request>>> {
        if self.run.is_none() {
            ensure!(self.opened.elapsed() < DEADLINE, "xtd handshake expired");
        }
        let mut buf = [0; 32 * 1024];
        match self.socket.read(&mut buf) {
            Ok(0) => bail!("disconnected"),
            Ok(n) => {
                if let Some(r) = &mut self.relay {
                    r.push(&buf[..n]);
                    return Ok(None);
                }
                self.input.extend_from_slice(&buf[..n]);
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let request = decode_request(&self.input)?;
        if request.is_some() {
            self.input.clear();
        }
        Ok(request)
    }

    fn running(&self, state: &State, id: &str) -> bool {
        state.read_meta(id).is_ok_and(|m| m.pid == self.pid && m.state == RunState::Running && m.slot.is_some())
            && state.owner_alive(id)
    }

    fn reject(&mut self, why: &str) {
        let _ = send(&mut self.socket, &Reply::Error { message: why.into() });
    }
}

fn service_queue(state: &State, clients: &mut Vec<Peer>, authority: &mut Authority) -> Result<()> {
    authority.refresh()?;
    clients.retain_mut(|c| {
        if c.waiting && !c.verifier.permitted(authority) {
            c.reject("device removed from roster while waiting");
            return false;
        }
        true
    });
    let cfg = Config::load()?;
    let local = crate::shims::local(&cfg)?;
    let console = crate::availability::Console::local(&cfg);
    let outcomes = {
        // No socket writes under the allocation lock. If a caller stalls
        // here it cannot block other requests or hold a slot.
        let Some(_lock) = state.try_lock("queue.lock")? else { return Ok(()) };
        let plan = crate::run::plan(&cfg, state, console)?;
        let recover = crate::lease::needs_recovery(state, local)?;
        let mut outcomes = Vec::new();
        // Give a newly admitted peer a short window to claim its slot and
        // verify its inputs before offering the same job another slot.
        let mut pending: std::collections::HashSet<_> = clients
            .iter()
            .filter(|c| !c.waiting && c.relay.is_none() && c.opened.elapsed() < Duration::from_secs(1))
            .filter_map(|c| c.key.as_ref())
            .collect();
        for (index, c) in clients.iter().enumerate().filter(|(_, c)| c.waiting) {
            let Some(id) = &c.run else { continue };
            let Some(ticket) = plan.tickets.iter().find(|t| {
                t.id == *id
                    && t.pid == c.pid
                    && t.key == format!("shim-{id}")
                    && t.eligible.first().is_some_and(|first| first == local)
                    && t.eligible.iter().skip(1).all(|name| {
                        let Some(target) = cfg.targets.get(name) else { return false };
                        let needs = cfg.intercept.selectors(t.demand.class);
                        crate::overflow::allows_class(&cfg, t.demand.class)
                            && cfg.intercept.permits(name, target)
                            && t.demand.selectors == needs
                            && cfg.intercept.match_target(t.demand.class, target).is_ok_and(|labels| {
                                labels.is_empty()
                                    || t.demand.software.get(name).is_some_and(|pending| pending.labels == labels)
                            })
                    })
            }) else {
                outcomes.push((index, Reply::Error { message: "no matching local ticket".into() }));
                continue;
            };
            let grant = c.verifier.grant(authority);
            if ticket.demand.principal != grant.map(|g| g.principal())
                || grant.is_some_and(|g| {
                    c.key.is_some()
                        || crate::identity::agent::verify_request(state, ticket, g).is_err()
                        || ticket.demand.agent.as_deref() != Some(&format!("agent-{}", g.key))
                })
            {
                outcomes.push((index, Reply::Error { message: "unauthorised agent ticket".into() }));
                continue;
            }
            if let Some(key) = &c.key {
                let leader = clients.iter().find_map(|other| {
                    let run = other.run.as_ref()?;
                    (run != id
                        && other.key.as_ref() == Some(key)
                        && other.relay.as_ref().is_some_and(merge::Relay::available)
                        && other.running(state, run))
                    .then_some(run)
                });
                if let Some(leader) = leader {
                    outcomes.push((index, Reply::Joined { run: id.clone(), leader: leader.clone() }));
                    continue;
                }
                if pending.contains(key) {
                    continue;
                }
            }
            let decision = plan.given.get(id).context("no decision for queued run")?;
            if decision.target.is_some() || ticket.eligible.iter().all(|n| decision.impossible.contains(n)) {
                if let Some(key) = &c.key {
                    pending.insert(key);
                }
                outcomes.push((index, Reply::Ready { run: id.clone() }));
            } else if (decision.probe || recover) && Instant::now() >= c.next_probe {
                outcomes.push((index, Reply::Probe { run: id.clone() }));
            } else if crate::placement::record(state, ticket, &plan.targets, decision, None).is_err() {
                outcomes.push((index, Reply::Error { message: "couldn't record placement".into() }));
            }
        }
        outcomes
    };
    for (index, reply) in outcomes.into_iter().rev() {
        if let Reply::Joined { leader, .. } = &reply {
            // Another outcome in this batch may have taken the last
            // subscriber slot. Keep this request queued in that case.
            if !clients
                .iter()
                .any(|c| c.run.as_ref() == Some(leader) && c.relay.as_ref().is_some_and(merge::Relay::available))
            {
                continue;
            }
            let mut follower = clients.swap_remove(index);
            if let Some(relay) =
                clients.iter_mut().find(|c| c.run.as_ref() == Some(leader)).and_then(|c| c.relay.as_mut())
                && send(&mut follower.socket, &reply).is_ok()
            {
                let _ = relay.attach(follower.socket);
            }
            continue;
        }
        let c = &mut clients[index];
        c.opened = Instant::now();
        if matches!(reply, Reply::Probe { .. }) {
            c.next_probe = Instant::now() + Duration::from_secs(1);
        }
        c.waiting = false;
        if send(&mut c.socket, &reply).is_err() || matches!(reply, Reply::Error { .. }) {
            clients.swap_remove(index);
        }
    }
    Ok(())
}

struct Bound {
    path: PathBuf,
    inode: u64,
}

impl Drop for Bound {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| m.ino() == self.inode && m.file_type().is_socket()) {
            let _ = fs::remove_file(&self.path);
            if let Some(dir) = self.path.parent() {
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

pub fn serve() -> Result<i32> {
    let args: Vec<_> = env::args().skip(2).collect();
    let idle = match args.as_slice() {
        [] => IDLE,
        [flag] if flag == "--persistent" => 0,
        [flag, n] if flag == "--idle-seconds" => {
            let seconds = n.parse()?;
            ensure!(seconds > 0, "idle timeout must be positive");
            seconds
        }
        _ => bail!("usage: xtd serve [--idle-seconds N | --persistent]"),
    };
    ensure!(!crate::identity::agent::present(), "agent credentials cannot serve the local queue");
    let signals = Signals::install()?;
    let state = State::open()?;
    let cfg = Config::load()?;
    crate::shims::local(&cfg)?;
    let config = hash(&cfg.path.canonicalize()?);
    let _owner = state.try_lock("daemon.lock")?.context("xtd is already running")?;
    let mut authority = Authority::open(&state)?;
    let path = endpoint(&state)?;
    if let Ok(m) = fs::symlink_metadata(&path) {
        ensure!(m.uid() == uid() && m.file_type().is_socket(), "won't replace {}", path.display());
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path).context("can't bind the local xtd socket")?;
    let _bound = Bound { inode: path.symlink_metadata()?.ino(), path };
    listener.set_nonblocking(true)?;
    let salt = crate::time::nonce();
    if idle == 0 {
        crate::update::schedule();
    }
    let mut clients = Vec::<Peer>::new();
    let mut last = Instant::now();
    let mut next = last;
    while signals.stop().is_none() && state.root.is_dir() {
        for _ in 0..64 {
            match listener.accept() {
                Ok((stream, _)) => {
                    if clients.len() < MAX_CLIENTS
                        && let Ok(c) = Peer::accept(stream, &config, &salt, authority.enrolled())
                    {
                        clients.push(c);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let mut stop = false;
        let mut commands = Vec::new();
        clients.retain_mut(|c| {
            let req = match c.read() {
                Ok(Some(envelope)) => match authority.refresh().and_then(|_| c.verifier.check(envelope, &authority)) {
                    Ok(req) => req,
                    Err(e) => {
                        c.reject(&e.to_string());
                        return false;
                    }
                },
                Ok(None) => return true,
                Err(_) => return false,
            };
            if c.verifier.grant(&authority).is_some() && !matches!(&req, Request::Wait { key: None, .. }) {
                c.reject("agent request not permitted");
                return false;
            }
            match req {
                Request::Publish { run }
                    if c.run.as_ref() == Some(&run) && !c.waiting && c.key.is_some() && c.running(&state, &run) =>
                {
                    c.relay = Some(merge::Relay::default());
                    next = Instant::now();
                    send(&mut c.socket, &Reply::Publishing).is_ok()
                }
                Request::Wait { run, key }
                    if !c.waiting
                        && key.as_ref().is_none_or(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()))
                        && c.run.as_ref().is_none_or(|prev| prev == &run)
                        && !run.is_empty()
                        && run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
                {
                    c.key = key;
                    c.run = Some(run);
                    c.waiting = true;
                    next = Instant::now();
                    true
                }
                Request::Status | Request::Stop if c.run.is_none() => {
                    if let Ok(socket) = c.socket.try_clone() {
                        commands.push((socket, req));
                    }
                    false
                }
                _ => false,
            }
        });
        let active = clients.iter().filter(|c| c.run.is_some()).count();
        let waiting = clients.iter().filter(|c| c.waiting).count();
        for (mut socket, req) in commands {
            let reply = match req {
                Request::Stop if !clients.is_empty() => Reply::Error { message: "xtd still has clients".into() },
                Request::Stop => {
                    stop = true;
                    Reply::Stopped
                }
                _ => Reply::Status { pid: std::process::id(), waiting, clients: active, idle_seconds: idle },
            };
            let _ = send(&mut socket, &reply);
        }
        if active > 0 {
            last = Instant::now();
        }
        if stop || (idle > 0 && clients.is_empty() && last.elapsed() >= Duration::from_secs(idle)) {
            break;
        }
        if waiting > 0 && Instant::now() >= next {
            if let Err(e) = service_queue(&state, &mut clients, &mut authority) {
                for c in clients.iter_mut().filter(|c| c.waiting) {
                    c.reject(&e.to_string());
                }
                clients.retain(|c| !c.waiting);
            }
            next = Instant::now() + Duration::from_millis(250);
        }
        let mut poll = Vec::with_capacity(clients.len() + 1);
        poll.push(libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        poll.extend(clients.iter().map(|c| libc::pollfd {
            fd: c.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }));
        // SAFETY: all descriptors are kept alive through this call.
        let count = unsafe { libc::poll(poll.as_mut_ptr(), poll.len() as _, if waiting > 0 { 250 } else { 500 }) };
        if count < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(0)
}
