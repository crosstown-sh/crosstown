//! A member connection to an owned SSH worker can carry the same signed
//! sync as a direct peer. A matching fingerprint saves the TLS handshake.
//! It never grants membership or authorises any work by itself.
use super::*;
use crate::{identity::pair::Vault, kind::ssh::Remote, proc};
use std::{
    fs::File,
    os::{
        fd::{AsFd, AsRawFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::Stdio,
};

// A new SSH channel has distinct input and output pipes. Bound the whole
// exchange, including short writes of large rosters, to the caller's deadline.
pub(super) struct Pipes<R, W> {
    reader: R,
    writer: W,
    input: libc::pollfd,
    output: libc::pollfd,
    until: Instant,
}
impl<R: Read + AsRawFd, W: Write + AsRawFd> Pipes<R, W> {
    pub(super) fn new(reader: R, writer: W, until: Instant) -> io::Result<Self> {
        let input = proc::pipe(&reader, libc::POLLIN)?;
        let output = proc::pipe(&writer, libc::POLLOUT)?;
        Ok(Self { reader, writer, input, output, until })
    }
}

fn transfer(fd: &mut libc::pollfd, until: Instant, mut action: impl FnMut() -> io::Result<usize>) -> io::Result<usize> {
    loop {
        if Instant::now() >= until {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if crate::signals::stopping() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        match action() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            result => return result,
        }
        // SAFETY: the owned pipe stays open and borrowed throughout poll.
        if unsafe { libc::poll(fd, 1, 50) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}
impl<R: Read, W> Read for Pipes<R, W> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        transfer(&mut self.input, self.until, || self.reader.read(b))
    }
}
impl<R, W: Write> Write for Pipes<R, W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        transfer(&mut self.output, self.until, || self.writer.write(b))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

pub(super) fn fingerprint(auth: &Authority, device: &str) -> Result<String> {
    let (pin, current) = trusted(auth)?;
    ensure!(current.devices.iter().any(|d| d == device), "worker device missing from roster");
    let bytes = serde_json::to_vec(&("crosstown/worker-roster/v1", &pin.admin, device, &current.signature))?;
    Ok(hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref()))
}

fn channel(session: &str, work: &Path, target: &str) -> Result<String> {
    Ok(serde_json::to_string(&("crosstown/worker-sync/v1", session, work, target))?)
}

pub(super) fn respond(
    mut io: impl Read + Write,
    state: State,
    work: &Path,
    target: &str,
    stamp: &str,
    vault: &Vault,
) -> Result<()> {
    super::super::decode::<32>(stamp)?;
    let auth = Authority::open(&state)?;
    let (p, _) = trusted(&auth)?;
    if fingerprint(&auth, &p.device)? == stamp {
        io.write_all(b"=")?;
        io.flush()?;
        return Ok(());
    }
    let signer = vault.load(&p.device).context("worker keychain unavailable for roster sync")?;
    let server = Server::new(state, auth, Arc::new(signer), None)?;
    io.write_all(b"+")?;
    io.flush()?;
    let (mut tls, session) = tls::accept_io(io, server.config.clone())?;
    let signed: Signed = receive(&mut tls)?;
    ensure!(matches!(signed.request.operation, Operation::Sync {}), "expected roster sync");
    let reply = server.answer(signed, &channel(&session, work, target)?).unwrap_or(Reply::Refused {});
    send(&mut tls, &reply)
}

pub(crate) fn serve(state: State, work: &Path, target: &str, stamp: &str) -> Result<()> {
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let io = Pipes::new(input, output, Instant::now() + TIMEOUT)?;
    respond(io, state, work, target, stamp, &Vault::System)
}

pub(super) fn reconcile(
    mut io: impl Read + Write,
    state: &State,
    mut auth: Authority,
    device: &str,
    work: &Path,
    target: &str,
    vault: &Vault,
) -> Result<()> {
    let mut tag = [0];
    io.read_exact(&mut tag).context("worker roster unavailable, check queue.toml, xtd and the worker keychain")?;
    let (pin, old) = trusted(&auth)?;
    let revision = old.revision;
    if tag[0] == b'=' {
        auth.refresh()?;
        ensure!(trusted(&auth)?.1.revision == revision, "local roster changed during sync");
        return Ok(());
    }
    ensure!(tag[0] == b'+', "unexpected worker roster response");
    let signer = vault.load(&pin.device)?;
    // The name is unused. TLS authenticates the exact raw device key,
    // has no CA fallback and never sends SNI or performs a DNS lookup.
    let addr = rustls::pki_types::ServerName::try_from("worker.invalid")?;
    let (io, binding) = tls::connect_io(io, device, addr)?;
    let mut stream = Some((io, channel(&binding, work, target)?));
    exchange_over(state, device, None, &signer, auth, || stream.take().context("unexpected roster retry"))?;
    Ok(())
}

pub(crate) fn sync(
    remote: &Remote,
    state: &State,
    name: &str,
    t: &config::Target,
    deadline: Option<Instant>,
) -> Result<()> {
    if t.kind == config::Kind::Xtd {
        // Every direct channel performs the signed handshake itself.
        return Ok(());
    }
    let Some(device) = t.worker_device.as_deref() else { return Ok(()) };
    // An agent, including an already delegated terminal, can never
    // initiate a member exchange or access the owner's keychain.
    if agent::current(state)?.is_some() {
        return Ok(());
    }
    let until = deadline.map_or(Instant::now() + TIMEOUT, |d| d.min(Instant::now() + TIMEOUT));
    proc::check(Some(until))?;
    let auth = Authority::open(state)?;
    ensure!(auth.enrolled(), "signed worker requires device enrolment");
    let stamp = fingerprint(&auth, device)?;
    let mut child = remote
        .helper_command(&["roster", &remote.work_dir, name, &stamp])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| {
        let io = Pipes::new(
            child.stdout.take().context("missing roster output")?,
            child.stdin.take().context("missing roster input")?,
            until,
        )?;
        reconcile(io, state, auth, device, remote.work_dir.as_ref(), name, &Vault::System)?;
        loop {
            proc::check(Some(until))?;
            if let Some(status) = proc::reap_group(&mut child)? {
                ensure!(status.success(), "worker did not confirm roster sync");
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
    })();
    if result.is_err() {
        proc::terminate(&mut child)
    }
    result.context("cannot synchronise worker roster")
}
