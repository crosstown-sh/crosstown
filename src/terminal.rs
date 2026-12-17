//! Local terminal transport. Only the supervisor's child owns the controlling
//! terminal. xtd keeps the master open independently of any attaching client.
//! Each client reads the run log from its own offset, so a disconnected or
//! slow reader cannot stall the program. The socket carries input and resizes.
mod geometry;
mod restore;
pub use restore::restore_screen;
mod worker;
use crate::{
    gate, run,
    signals::Signals,
    state::{RunState, State},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{self, IsTerminal, Read, Seek, SeekFrom, Write},
    os::unix::process::CommandExt,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
pub(crate) use worker::attach_worker;

pub fn socket(state: &State, run: &str) -> Result<PathBuf> {
    gate::named_endpoint(state, &format!("pty-{run}"))
}

pub(crate) fn interactive_size() -> Option<(u16, u16)> {
    if !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || std::env::var_os("TERM").is_some_and(|t| t == "dumb")
    {
        return None;
    }
    let [a, b, c, d] = window();
    let (rows, cols) = (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
    Some((if rows == 0 { 24 } else { rows.min(200) }, if cols == 0 { 80 } else { cols.min(500) }))
}

fn window() -> [u8; 4] {
    let mut size = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: the kernel writes a single winsize when stdin is a tty.
    unsafe {
        libc::ioctl(0, libc::TIOCGWINSZ, &mut size);
    }
    let [a, b] = size.ws_row.to_be_bytes();
    let [c, d] = size.ws_col.to_be_bytes();
    [a, b, c, d]
}

pub fn resize(master: &File, [a, b, c, d]: [u8; 4]) {
    let size = libc::winsize {
        ws_row: u16::from_be_bytes([a, b]).max(1),
        ws_col: u16::from_be_bytes([c, d]).max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the descriptor and the winsize are valid throughout this call.
    unsafe {
        libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size);
    }
}

struct Raw(Option<libc::termios>);
impl Raw {
    fn enter() -> io::Result<Self> {
        if !io::stdin().is_terminal() {
            return Ok(Self(None));
        }
        // SAFETY: tcgetattr initializes the structure, and cfmakeraw changes
        // only the copy. Drop restores the original settings.
        unsafe {
            let mut prev = std::mem::zeroed();
            if libc::tcgetattr(0, &mut prev) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = prev;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(Some(prev)))
        }
    }
}
impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(prev) = &self.0 {
            // SAFETY: prev came from tcgetattr on the same descriptor.
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, prev);
            }
        }
    }
}

pub struct Terminal {
    pub master: File,
    _raw: Raw,
    socket: Option<PathBuf>,
}
impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(path) = &self.socket {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The pushed xtd gives the PTY its own private directory. Use exactly
/// the same line discipline and input framing as the local supervisor.
pub fn host_pty(cmd: &mut Command, root: PathBuf) -> Result<Terminal> {
    open(cmd, &State { root }, "host", true)
}

/// Tunnel an attachment through the SSH pipe. Wait for the PTY owner to
/// acknowledge detach before returning that acknowledgement over SSH.
pub fn host_input(root: PathBuf, sync: bool) -> Result<()> {
    let stream = host_keyboard(root.clone())?;
    if sync {
        geometry::send(&root, io::stdout().lock())?;
    }
    if forward_input(stream, || Ok(()))? {
        io::stdout().write_all(&DETACH)?;
    }
    Ok(())
}

pub fn host_keyboard(root: PathBuf) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(socket(&State { root }, "host")?)?;
    gate::peer(&stream)?;
    // A dropped tunnel may have left complete input and resize frames
    // queued in the owner. Wait for that stream to drain before reading
    // either the worker screen or its size history.
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(&BARRIER)?;
    let mut ack = [0; 2];
    stream.read_exact(&mut ack)?;
    ensure!(ack == BARRIER, "worker did not confirm keyboard handoff");
    stream.set_read_timeout(None)?;
    Ok(stream)
}

/// Returns true only on a detach confirmed by the actual PTY owner.
pub fn forward_input(mut stream: UnixStream, mut check: impl FnMut() -> Result<()>) -> Result<bool> {
    let mut stdin = io::stdin().lock();
    let mut buf = [0; 4096];
    loop {
        let mut header = [0; 2];
        if let Err(e) = stdin.read_exact(&mut header) {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                return Ok(false);
            }
            return Err(e.into());
        }
        if header == DETACH {
            stream.write_all(&header)?;
            let mut reply = [0; 2];
            stream.read_exact(&mut reply)?;
            ensure!(reply == DETACH, "terminal did not acknowledge detach");
            return Ok(true);
        }
        let size = match u16::from_be_bytes(header) {
            0 => 4,
            n => n as usize,
        };
        ensure!(size <= buf.len(), "invalid terminal input");
        stdin.read_exact(&mut buf[..size])?;
        check()?;
        stream.write_all(&header)?;
        stream.write_all(&buf[..size])?;
    }
}

pub fn open(cmd: &mut Command, state: &State, id: &str, session: bool) -> Result<Terminal> {
    let (master, slave) = pty_pair()?;
    resize(&master, window());
    cmd.stdout(slave.try_clone()?).stderr(slave);
    attach_master(master, state, id, session)
}

pub fn pty_pair() -> Result<(File, File)> {
    let (mut m, mut s) = (-1, -1);
    // SAFETY: openpty writes two newly owned descriptors on success. Default
    // line discipline and window are requested. No name buffer is used.
    let (master, slave) = unsafe {
        if libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) < 0 {
            return Err(io::Error::last_os_error()).context("cannot open terminal");
        }
        (File::from_raw_fd(m), File::from_raw_fd(s))
    };
    for fd in [m, s] {
        // SAFETY: both descriptors are owned above.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok((master, slave))
}

fn attach_master(master: File, state: &State, id: &str, session: bool) -> Result<Terminal> {
    let mut input = master.try_clone()?;
    let mut terminal = Terminal { master, _raw: Raw(None), socket: None };
    if session {
        let path = socket(state, id)?;
        let listener = UnixListener::bind(&path)?;
        terminal.socket = Some(path);
        // Host PTYs have a private transcript separate from the original
        // client's mirror. Include resizes by invited keyboards here too.
        let host = (id == "host").then(|| state.root.clone());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                if gate::peer(&stream).is_ok() {
                    let _ = receive(&mut stream, &mut input, host.as_deref());
                }
            }
        });
    } else {
        terminal._raw = Raw::enter()?;
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                resize(&input, window());
                if !ready(100) {
                    continue;
                }
                match io::stdin().read(&mut buf) {
                    Ok(0) => {
                        let _ = input.write_all(&[4]);
                        break;
                    }
                    Ok(n) => {
                        if input.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }
    Ok(terminal)
}

// A client can type and detach in one read. Do not close the connection
// before xtd has verified the peer and handed every preceding byte to the
// PTY. On Darwin a peer that has already exited can lose its credentials.
const DETACH: [u8; 2] = u16::MAX.to_be_bytes();
const BARRIER: [u8; 2] = (u16::MAX - 1).to_be_bytes();

fn receive(stream: &mut UnixStream, master: &mut File, host: Option<&std::path::Path>) -> Result<()> {
    let mut buf = [0u8; 4096];
    loop {
        let mut header = [0u8; 2];
        stream.read_exact(&mut header)?;
        if host.is_some() && header == BARRIER {
            stream.write_all(&BARRIER)?;
            continue;
        }
        if header == DETACH {
            stream.write_all(&DETACH)?;
            return Ok(());
        }
        let n = u16::from_be_bytes(header) as usize;
        if n == 0 {
            let mut size = [0u8; 4];
            stream.read_exact(&mut size)?;
            if let Some(host) = host
                && let Ok(log) = std::fs::metadata(host.join("log"))
            {
                let _ = geometry::record(&host.join("terminal-sizes"), log.len(), size);
            }
            resize(master, size);
        } else {
            ensure!(n <= buf.len(), "terminal input too long");
            stream.read_exact(&mut buf[..n])?;
            master.write_all(&buf[..n])?;
        }
    }
}

fn ready(ms: i32) -> bool {
    let mut poll = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, valid for the call.
    unsafe { libc::poll(&mut poll, 1, ms) > 0 }
}

/// Keep the local stream open for both the SSH input and its detach ack.
/// Closing the last writer lets the helper exit even on client disconnect.
struct Tunnel {
    child: Child,
    stream: UnixStream,
    closed: Option<Instant>,
}

impl Tunnel {
    fn open(command: Command) -> Result<Self> {
        Self::open_with(command, Stdio::null())
    }

    fn open_with(mut command: Command, stderr: Stdio) -> Result<Self> {
        let (stream, peer) = UnixStream::pair()?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let child = command
            .stdin(Stdio::from(OwnedFd::from(peer.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .stderr(stderr)
            .process_group(0)
            .spawn()?;
        Ok(Self { child, stream, closed: None })
    }

    // A command may finish before a new keyboard channel even reaches it.
    // Give the output follower time to receive the normal exit in that case.
    fn disconnected(&mut self) -> io::Result<bool> {
        if self.child.try_wait()?.is_none() {
            return Ok(false);
        }
        Ok(self.closed.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(2))
    }
}
impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Write);
        if !matches!(crate::kind::wait_for(&mut self.child, Duration::from_secs(1)), Ok(Some(_))) {
            crate::proc::terminate(&mut self.child);
        }
    }
}

/// The foreground exec has no detach gesture. Forward all bytes, including
/// Ctrl-], and keep terminal restoration on the command's owning thread.
pub(crate) struct Foreground {
    _raw: Raw,
    tunnel: Tunnel,
}
impl Foreground {
    pub(crate) fn disconnected(&mut self) -> io::Result<bool> {
        self.tunnel.disconnected()
    }
}
pub(crate) fn foreground(command: Command) -> Result<Foreground> {
    let tunnel = Tunnel::open(command)?;
    let mut stream = tunnel.stream.try_clone()?;
    let raw = Raw::enter()?;
    std::thread::spawn(move || -> io::Result<()> {
        let mut size = None;
        let mut buf = [0u8; 4096];
        loop {
            let next = window();
            if size != Some(next) {
                stream.write_all(&[0, 0])?;
                stream.write_all(&next)?;
                size = Some(next);
            }
            if ready(60) {
                let n = io::stdin().read(&mut buf)?;
                if n == 0 {
                    stream.write_all(&[0, 1, 4])?;
                    return Ok(());
                }
                stream.write_all(&(n as u16).to_be_bytes())?;
                stream.write_all(&buf[..n])?;
            }
        }
    });
    Ok(Foreground { _raw: raw, tunnel })
}

pub(crate) struct Keyboard {
    pub command: Command,
    pub sync: bool,
}

/// CLI and HTTP attachments share the same lock, peer checks, transcript
/// and optional SSH helper. Drop the lock last, after the input connection.
pub(crate) struct Attachment {
    pub log: File,
    stream: Option<UnixStream>,
    tunnel: Option<Tunnel>,
    sizes: PathBuf,
    pub changed_from: Option<u64>,
    _owner: crate::state::Lock,
}

impl Attachment {
    pub fn open(state: &State, run: &str, initial: bool, remote: Option<Keyboard>) -> Result<Self> {
        let _owner = state.try_lock(&format!("runs/{run}/attach.lock"))?.context("terminal already attached")?;
        use std::os::unix::fs::OpenOptionsExt;
        let mut log =
            File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(state.log_path(run))?;
        ensure!(log.metadata()?.is_file(), "invalid terminal log");
        let sizes = state.run_dir(run).join("terminal-sizes");
        let sync = remote.as_ref().is_some_and(|k| k.sync) && !initial;
        let mut tunnel = remote.map(|k| Tunnel::open(k.command)).transpose()?;
        let mut changed_from = None;
        if sync && let Some(ssh) = tunnel.as_mut() {
            changed_from = geometry::synchronize(&ssh.stream, &log, &sizes, || {
                ensure!(
                    !crate::signals::stopping() && state.owner_alive(run) && ssh.child.try_wait()?.is_none(),
                    "terminal owner disconnected during handoff"
                );
                Ok(())
            })?;
        }
        if !initial {
            log.seek(SeekFrom::Start(log.metadata()?.len().saturating_sub(1024 * 1024)))?;
        }
        let stream = if let Some(ssh) = &tunnel {
            Some(ssh.stream.try_clone()?)
        } else {
            match UnixStream::connect(socket(state, run)?) {
                Ok(s) => {
                    ensure!(gate::peer(&s)? == state.read_meta(run)?.pid, "unexpected terminal owner");
                    s.set_write_timeout(Some(Duration::from_secs(2)))?;
                    Some(s)
                }
                Err(e) if !initial => return Err(e.into()),
                Err(_) => None,
            }
        };

        Ok(Self { log, stream, tunnel, sizes, changed_from, _owner })
    }
    pub fn sizes(&self, end: u64) -> Vec<(u64, u16, u16)> {
        geometry::history(&self.sizes, end).unwrap_or_default()
    }
    pub fn check(&mut self) -> Result<()> {
        if let Some(ssh) = self.tunnel.as_mut() {
            ensure!(!ssh.disconnected()?, "SSH input disconnected, use xt attach to reconnect");
        }
        Ok(())
    }
    pub fn send(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!((1..=4096).contains(&bytes.len()), "invalid terminal data length");
        let stream = self.stream.as_mut().context("terminal input disconnected")?;
        stream.write_all(&(bytes.len() as u16).to_be_bytes())?;
        stream.write_all(bytes)?;
        Ok(())
    }
    pub fn size(&mut self, size: [u8; 4]) -> Result<()> {
        let stream = self.stream.as_mut().context("terminal input disconnected")?;
        let offset = self.log.metadata().ok().map(|m| m.len());
        stream.write_all(&[0, 0])?;
        stream.write_all(&size)?;
        if let Some(offset) = offset {
            let _ = geometry::record(&self.sizes, offset, size);
        }
        Ok(())
    }
    pub fn detach(&mut self) -> Result<()> {
        let mut stream = self.stream.take().context("terminal input disconnected")?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.write_all(&DETACH)?;
        let mut reply = [0; 2];
        stream.read_exact(&mut reply).context("terminal did not confirm detach")?;
        ensure!(reply == DETACH, "invalid detach reply");
        Ok(())
    }
}

pub fn attach(state: &State, run: &str, sig: &Signals, initial: bool, remote: Option<Keyboard>) -> Result<i32> {
    let mut attachment = Attachment::open(state, run, initial, remote)?;
    let interactive = interactive_size();
    let _raw = Raw::enter()?;
    let _reset = restore::Reset(interactive.is_some());
    let mut recovery = None;
    if !initial && let Some((rows, cols)) = interactive {
        let mut view = restore_screen(&mut attachment.log, &state.run_dir(run), rows, cols, true, || {
            ensure!(sig.stop().is_none(), "terminal recovery cancelled");
            Ok(())
        })?;
        io::stdout().write_all(&view.screen)?;
        io::stdout().flush()?;
        view.screen = Vec::new();
        recovery = Some(view);
    }
    let mut size = None;
    let mut buf = [0u8; 4096];
    let mut out = io::stdout().lock();
    let mut keyboard = true;
    loop {
        let meta = state.read_meta(run)?;
        let n = attachment.log.read(&mut buf)?;
        if n > 0 {
            let bytes = &buf[..n];
            out.write_all(recovery.as_mut().map_or(bytes, |view| view.live(bytes)))?;
            out.flush()?;
        }
        if !meta.is_live() {
            if n > 0 {
                continue;
            }
            return Ok(match meta.state {
                RunState::Timeout => run::TIMED_OUT,
                RunState::Cancelled => run::CANCELLED,
                _ => meta.exit.unwrap_or(run::CANNOT_RUN),
            });
        }
        ensure!(state.owner_alive(run), "terminal owner lost");
        if sig.stop().is_some() {
            return Ok(0);
        }
        attachment.check()?;
        if attachment.stream.is_some() {
            let next = window();
            if size != Some(next) {
                if attachment.size(next).is_err() {
                    attachment.stream = None;
                    continue;
                }
                size = Some(next);
            }
            if keyboard && ready(if n == 0 { 30 } else { 0 }) {
                let n = io::stdin().read(&mut buf)?;
                if n == 0 {
                    keyboard = false;
                    continue;
                }
                let count = buf[..n].iter().position(|&c| c == 0x1d).unwrap_or(n);
                if count > 0 {
                    attachment.send(&buf[..count])?;
                }
                if count < n {
                    attachment.detach()?;
                    return Ok(0);
                }
            }
        }
        if n == 0 && (!keyboard || attachment.stream.is_none()) {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}
