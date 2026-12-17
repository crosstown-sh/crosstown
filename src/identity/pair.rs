//! One connection and one code per attempt. A is the new device, B is the
//! administrator. SPAKE2 binds both messages to the two role identities.
//! The encrypted proof and roster provide explicit key confirmation.
use super::*;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::{
    io::{self, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const JOIN: &[u8] = b"crosstown/pair/v1/new";
const ADMIN: &[u8] = b"crosstown/pair/v1/admin";
const PROOF: u8 = 1;
const GRANT: u8 = 2;
const MAX: usize = 128 * 1024;
const LIMIT: Duration = Duration::from_secs(120);

struct Wire {
    cancelled: Cancel,
    socket: TcpStream,
    deadline: Instant,
}

impl Wire {
    fn remaining(&self) -> Result<Duration> {
        ensure!(!crate::signals::stopping() && !(self.cancelled)(), "pairing cancelled");
        Ok(self
            .deadline
            .checked_duration_since(Instant::now())
            .context("pairing timed out")?
            .min(Duration::from_millis(250)))
    }
    fn transfer(&mut self, mut buf: &mut [u8], write: bool) -> Result<()> {
        while !buf.is_empty() {
            let remaining = self.remaining()?;
            let result = if write {
                self.socket.set_write_timeout(Some(remaining))?;
                self.socket.write(buf)
            } else {
                self.socket.set_read_timeout(Some(remaining))?;
                self.socket.read(buf)
            };
            match result {
                Ok(0) => bail!("pairing interrupted or code rejected"),
                Ok(n) => buf = &mut buf[n..],
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    fn send(&mut self, mut message: Vec<u8>) -> Result<()> {
        ensure!(message.len() <= MAX, "pairing message is too large");
        self.transfer(&mut (message.len() as u32).to_be_bytes(), true)?;
        self.transfer(&mut message, true)
    }
    fn receive(&mut self) -> Result<Vec<u8>> {
        let mut len = [0; 4];
        self.transfer(&mut len, false)?;
        let n = u32::from_be_bytes(len) as usize;
        ensure!((1..=MAX).contains(&n), "invalid pairing frame");
        let mut frame = vec![0; n];
        self.transfer(&mut frame, false)?;
        Ok(frame)
    }
}

struct Channel {
    wire: Wire,
    cipher: LessSafeKey,
    transcript: Vec<u8>,
}

impl Channel {
    fn exchange(mut wire: Wire, code: &str, new_device: bool) -> Result<Self> {
        let password = Password::new(code.as_bytes());
        let (a, b) = (Identity::new(JOIN), Identity::new(ADMIN));
        let (spake, out) = if new_device {
            Spake2::<Ed25519Group>::start_a(&password, &a, &b)
        } else {
            Spake2::<Ed25519Group>::start_b(&password, &a, &b)
        };
        wire.send(out.clone())?;
        let incoming = wire.receive()?;
        let secret = Zeroizing::new(spake.finish(&incoming).map_err(|_| anyhow::anyhow!("invalid pairing exchange"))?);
        let key = UnboundKey::new(&CHACHA20_POLY1305, &secret).map_err(|_| anyhow::anyhow!("invalid pairing key"))?;
        let mut transcript = b"crosstown/pair/v1/proof".to_vec();
        let (first, second) = if new_device { (out, incoming) } else { (incoming, out) };
        transcript.extend(first);
        transcript.extend(second);
        Ok(Self { wire, cipher: LessSafeKey::new(key), transcript })
    }

    // There is exactly one message per direction under each fresh key.
    fn seal(&mut self, direction: u8, message: &impl Serialize) -> Result<()> {
        let mut data = serde_json::to_vec(message)?;
        self.cipher
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key([direction; 12]),
                Aad::from(&self.transcript),
                &mut data,
            )
            .map_err(|_| anyhow::anyhow!("cannot seal pairing message"))?;
        self.wire.send(data)
    }
    fn open<T: DeserializeOwned>(&mut self, direction: u8) -> Result<T> {
        let mut data = self.wire.receive()?;
        let plain = self
            .cipher
            .open_in_place(Nonce::assume_unique_for_key([direction; 12]), Aad::from(&self.transcript), &mut data)
            .map_err(|_| anyhow::anyhow!("pairing code or message rejected"))?;
        Ok(serde_json::from_slice(plain)?)
    }
}

fn join(state: &State, wire: Wire, code: &str, device: &Ed25519KeyPair, expected_admin: Option<&str>) -> Result<Pin> {
    let mut channel = Channel::exchange(wire, code, true)?;
    let id = key::public(device);
    let proof = hex(device.sign(&channel.transcript).as_ref());
    channel.seal(PROOF, &(&id, proof))?;
    let (admin, roster): (String, Roster) = channel.open(GRANT)?;
    ensure!(expected_admin.is_none_or(|expected| admin == expected), "unexpected pairing administrator");
    let p = Pin { admin, device: id };
    channel.wire.remaining()?;
    install(state, &p, &roster)?;
    Ok(p)
}

fn approve(state: &State, wire: Wire, code: &str, admin: &Ed25519KeyPair) -> Result<String> {
    let mut channel = Channel::exchange(wire, code, false)?;
    let (id, proof): (String, String) = channel.open(PROOF)?;
    verify(&id, &channel.transcript, &proof)?;
    let root = directory(state);
    let (p, roster) = {
        let _guard = state.try_lock("identity.lock")?.context("another identity operation is in progress")?;
        channel.wire.remaining()?;
        let p = pin(&root)?.context("missing device pin")?;
        ensure!(p.admin == key::public(admin) && p.admin != id, "incorrect admin key");
        let mut roster = latest(&root, &p.admin)?;
        ensure!(roster.devices.contains(&p.device), "admin device has been revoked");
        if !roster.devices.contains(&id) {
            roster.devices.push(id.clone());
            roster.advance(admin)?;
            update(&root, &p, &roster)?;
        }
        (p, roster)
    };
    // Commit before acknowledging. The new device keeps its pending key
    // so a lost answer can be recovered by pairing again with a new code.
    channel.seal(GRANT, &(p.admin, roster)).context("device approved but reply lost; repeat pairing to recover")?;
    Ok(id)
}

pub fn local(address: SocketAddr) -> bool {
    match address.ip() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    }
}

fn code(deadline: Instant) -> Result<Zeroizing<String>> {
    struct Echo(libc::termios);
    impl Drop for Echo {
        fn drop(&mut self) {
            // SAFETY: restore the terminal settings read from this input.
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &self.0);
            }
        }
    }
    // SAFETY: valid terminal attributes and a borrowed stdin descriptor.
    let _guard = unsafe {
        let mut old = std::mem::zeroed();
        if libc::isatty(0) == 1 {
            ensure!(libc::tcgetattr(0, &mut old) == 0, "cannot read terminal settings");
            let mut quiet = old;
            quiet.c_lflag &= !libc::ECHO;
            ensure!(libc::tcsetattr(0, libc::TCSANOW, &quiet) == 0, "cannot hide code input");
            Some(Echo(old))
        } else {
            None
        }
    };
    eprintln!("xt: enter the new device's pairing code");
    let mut answer = Zeroizing::new(String::new());
    let mut fd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    while !crate::signals::stopping() && Instant::now() < deadline {
        // SAFETY: readable stdin, one writable pollfd, no retained pointers.
        let ready = unsafe { libc::poll(&mut fd, 1, 150) };
        if ready < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        if ready == 0 {
            continue;
        }
        let mut byte = 0u8;
        // SAFETY: read a single byte into a valid stack destination.
        let read = unsafe { libc::read(0, (&raw mut byte).cast(), 1) };
        ensure!(read >= 0, "failed to read code");
        if read == 0 || byte == b'\n' {
            ensure!(answer.len() == 10, "expected a ten-digit hexadecimal code");
            return Ok(answer);
        }
        if matches!(byte, b'-' | b'\r' | b' ') {
            continue;
        }
        ensure!(byte.is_ascii_hexdigit() && answer.len() < 10, "invalid pairing code");
        answer.push(char::from(byte.to_ascii_lowercase()));
    }
    bail!("pairing cancelled or expired")
}

// The memory-only vault exists solely in unit-test builds. A production
// console and the CLI always use the operating system's keychain.
pub(crate) enum Vault {
    System,
    // Only for joining an existing roster under a dedicated service account.
    Worker {
        seed: Zeroizing<[u8; 32]>,
        admin: String,
    },
    #[cfg(test)]
    Memory(std::collections::BTreeMap<String, Zeroizing<[u8; 32]>>),
}

impl Vault {
    fn generate(&mut self) -> Result<Ed25519KeyPair> {
        match self {
            Self::System => key::generate(),
            Self::Worker { seed, .. } => key::pair(seed.as_slice()),
            #[cfg(test)]
            Self::Memory(keys) => {
                let seed = Zeroizing::new(key::random()?);
                let device = key::pair(seed.as_slice())?;
                keys.insert(key::public(&device), seed);
                Ok(device)
            }
        }
    }

    pub(super) fn load(&self, id: &str) -> Result<Ed25519KeyPair> {
        match self {
            Self::System => key::load(id),
            Self::Worker { seed, .. } => {
                let signer = key::pair(seed.as_slice())?;
                ensure!(key::public(&signer) == id, "worker credential does not match the enrolled device");
                Ok(signer)
            }
            #[cfg(test)]
            Self::Memory(keys) => key::pair(keys.get(id).context("key missing")?.as_slice()),
        }
    }

    pub(super) fn initialize_locked(&mut self, state: &State) -> Result<()> {
        ensure!(!matches!(self, Self::Worker { .. }), "a worker cannot create a roster");
        ensure!(pin(&directory(state))?.is_none(), "this device is already enrolled");
        let _daemon = state.try_lock("daemon.lock")?.context("stop the local daemon before enrolment")?;
        let admin = self.generate()?;
        let device = self.generate()?;
        let p = Pin { admin: key::public(&admin), device: key::public(&device) };
        let first = Roster::signed(&admin, 1, vec![p.device.clone()])?;
        install(state, &p, &first)
    }

    pub fn initialize(&mut self, state: &State) -> Result<()> {
        ensure!(!agent::present(), "agents cannot enrol devices");
        let _guard = state.try_lock("identity.lock")?.context("another identity operation is in progress")?;
        self.initialize_locked(state)
    }

    pub fn listen(&mut self, state: &State, address: SocketAddr) -> Result<Incoming> {
        ensure!(!agent::present(), "agents cannot pair devices");
        ensure!(local(address), "use a loopback or private pairing address");
        let identity = state.try_lock("identity.lock")?.context("another identity operation is in progress")?;
        ensure!(pin(&directory(state))?.is_none(), "this device is already enrolled");
        let daemon = state.try_lock("daemon.lock")?.context("stop the local daemon before pairing")?;
        let socket = TcpListener::bind(address)?;
        socket.set_nonblocking(true)?;
        let pending = state.root.join("pending-device.json");
        let device = if pending.try_exists()? {
            self.load(&read::<String>(&pending)?)?
        } else {
            let device = self.generate()?;
            persist(&pending, &key::public(&device))?;
            device
        };
        let password = Zeroizing::new(hex(&key::random()?[..5]));
        Ok(Incoming {
            socket,
            device,
            expected_admin: match self {
                Self::Worker { admin, .. } => Some(admin.clone()),
                _ => None,
            },
            password,
            deadline: Instant::now() + LIMIT,
            _identity: identity,
            _daemon: daemon,
        })
    }

    pub fn authorize(
        &self,
        state: &State,
        address: SocketAddr,
        expected_admin: Option<&str>,
        password: impl FnOnce() -> Result<Zeroizing<String>>,
        cancelled: Cancel,
    ) -> Result<String> {
        ensure!(!agent::present(), "agents cannot pair devices");
        ensure!(!matches!(self, Self::Worker { .. }), "a worker cannot approve devices");
        ensure!(local(address) && address.port() != 0, "use a loopback or private pairing address with a port");
        let p = pin(&directory(state))?.context("run xt device init on the admin machine first")?;
        ensure!(expected_admin.is_none_or(|v| v == p.admin), "admin changed");
        ensure!(latest(&directory(state), &p.admin)?.devices.contains(&p.device), "admin device has been revoked");
        let admin = self.load(&p.admin).context("pairing requires the admin key")?;
        let password = password()?;
        ensure!(!cancelled() && !crate::signals::stopping(), "pairing cancelled");
        let socket = TcpStream::connect_timeout(&address, Duration::from_secs(5))?;
        approve(
            state,
            Wire { socket, deadline: Instant::now() + Duration::from_secs(15), cancelled },
            &password,
            &admin,
        )
    }
}

pub type Cancel = Box<dyn Fn() -> bool + Send>;

pub struct Incoming {
    socket: TcpListener,
    device: Ed25519KeyPair,
    password: Zeroizing<String>,
    expected_admin: Option<String>,
    deadline: Instant,
    _identity: crate::state::Lock,
    _daemon: crate::state::Lock,
}

impl Incoming {
    pub fn address(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }
    pub fn public_key(&self) -> String {
        key::public(&self.device)
    }
    pub fn display_code(&self) -> Zeroizing<String> {
        Zeroizing::new(format!("{}-{}", &self.password[..5], &self.password[5..]))
    }
    pub fn expires_in(&self) -> u64 {
        LIMIT.as_secs()
    }
    pub fn wait(self, state: &State, cancelled: Cancel) -> Result<(String, String)> {
        let stream = loop {
            ensure!(
                !crate::signals::stopping() && !cancelled() && Instant::now() < self.deadline,
                "pairing cancelled or expired"
            );
            match self.socket.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => return Err(e.into()),
            }
        };
        drop(self.socket);
        stream.set_nonblocking(false)?;
        let p = join(
            state,
            Wire { socket: stream, deadline: self.deadline, cancelled },
            &self.password,
            &self.device,
            self.expected_admin.as_deref(),
        )?;
        let _ = fs::remove_file(state.root.join("pending-device.json"));
        Ok((p.device, p.admin))
    }
}

pub fn run(state: &State, listen: Option<SocketAddr>, remote: Option<SocketAddr>) -> Result<i32> {
    let mut vault = Vault::System;
    if let Some(address) = remote {
        let deadline = Instant::now() + LIMIT;
        let id = vault.authorize(state, address, None, || code(deadline), Box::new(|| false))?;
        println!("approved device {id}");
    } else {
        let address = listen.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)));
        let incoming = vault.listen(state, address)?;
        eprintln!("xt: run xt pair --approve {} on the admin device", incoming.address()?);
        eprintln!("xt: one-time code {} (expires in two minutes)", incoming.display_code().as_str());
        let (device, admin) = incoming.wait(state, Box::new(|| false))?;
        println!("paired device {device} with admin {admin}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wires() -> (Wire, Wire) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let outbound = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let inbound = listener.accept().unwrap().0;
        let deadline = Instant::now() + Duration::from_secs(10);
        (
            Wire { socket: outbound, deadline, cancelled: Box::new(|| false) },
            Wire { socket: inbound, deadline, cancelled: Box::new(|| false) },
        )
    }

    #[test]
    fn wrong_code_leaves_both_devices_unchanged_then_a_fresh_attempt_enrols_and_revokes() {
        let home = tempfile::tempdir().unwrap();
        let admin_state = State::at(home.path().join("admin")).unwrap();
        let new_state = State::at(home.path().join("joining")).unwrap();
        let admin = key::ephemeral().unwrap();
        let local_key = key::ephemeral().unwrap();
        let joining_key = key::ephemeral().unwrap();
        let id = key::public(&joining_key);
        let p = Pin { admin: key::public(&admin), device: key::public(&local_key) };
        let roster = Roster::signed(&admin, 1, vec![p.device.clone()]).unwrap();
        install(&admin_state, &p, &roster).unwrap();
        let pair = |code: &str| {
            let (a, b) = wires();
            std::thread::scope(|scope| {
                let peer = scope.spawn(|| join(&new_state, a, "abc4567890", &joining_key, None));
                let outcome = approve(&admin_state, b, code, &admin);
                (outcome, peer.join().unwrap())
            })
        };
        let (approval, joined) = pair("abc4567891");
        assert!(approval.is_err() && joined.is_err());
        assert!(!directory(&new_state).exists());
        assert_eq!(latest(&directory(&admin_state), &p.admin).unwrap().revision, 1);
        let (approval, joined) = pair("abc4567890");
        assert_eq!(approval.unwrap(), id);
        let new_pin = joined.unwrap();
        assert_eq!(new_pin.admin, p.admin);
        assert_eq!(new_pin.device, id);
        assert_eq!(latest(&directory(&new_state), &p.admin).unwrap().revision, 2);
        let mut authority = Authority::open(&admin_state).unwrap();
        let mut signer = Signer { key: joining_key.into(), sequence: 0 };
        let mut verifier = Verifier::new().unwrap();
        verifier.check(signer.sign("status", &verifier.challenge).unwrap(), &authority).unwrap();
        let removal = Roster::signed(&admin, 3, vec![p.device.clone()]).unwrap();
        update(&directory(&admin_state), &p, &removal).unwrap();
        authority.refresh().unwrap();
        assert!(!verifier.permitted(&authority));
        update(&directory(&new_state), &new_pin, &removal).unwrap();
        assert!(!Authority::open(&new_state).unwrap().permits(&id));
    }

    #[test]
    fn pairing_keeps_to_explicit_private_addresses_and_bounds_its_frames() {
        for addr in ["0.0.0.0:0", "[::]:0", "192.0.2.1:1234", "[2001:db8::1]:9876"] {
            assert!(!local(addr.parse().unwrap()));
        }
        for addr in ["127.0.0.1:0", "[::1]:0", "192.168.1.5:3456", "[fd00::1]:2345"] {
            assert!(local(addr.parse().unwrap()));
        }
        let (mut a, mut b) = wires();
        a.socket.write_all(&u32::MAX.to_be_bytes()).unwrap();
        assert!(b.receive().is_err());
        b.deadline = Instant::now();
        assert!(b.receive().is_err());
    }
}
