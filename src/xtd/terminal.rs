//! The SSH channel that delivers a command is disposable. Terminal output
//! is stored on the host, and a follower can reopen it at a byte offset.
//! A reconnect has no launch authority.
use super::{Slot, WAIT, lock};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Command, Stdio},
    thread::{self, sleep},
    time::{Duration, Instant},
};

fn directory(slot: &Slot) -> PathBuf {
    slot.dir().join(format!("terminal-{}", slot.id))
}

// The authenticated direct signer is set by the listener on each
// channel. A different allowed caller cannot take over a keyboard or
// acknowledge a transcript on behalf of the launch signer.
fn check_caller(dir: &std::path::Path) -> Result<()> {
    if let Ok(caller) = std::env::var("XT_DIRECT_CALLER") {
        ensure!(fs::read_to_string(dir.join("caller"))? == caller, "wrong terminal owner");
    }
    Ok(())
}

pub fn length(slot: &Slot) -> Result<u64> {
    Ok(fs::metadata(directory(slot).join("log"))?.len())
}

pub fn start(slot: &Slot) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args([super::PROTOCOL, "terminal-worker"])
        .arg(&slot.work)
        .arg(&slot.workspace)
        .arg(slot.number.to_string())
        .arg(&slot.id)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: create a new session before exec so SSH loss cannot kill xtd.
    unsafe {
        cmd.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut worker = cmd.spawn()?;
    let mut line = String::new();
    io::BufReader::new(worker.stdout.take().context("missing terminal control pipe")?).read_line(&mut line)?;
    ensure!(line == format!("ready {}\n", slot.id), "terminal worker refused");
    if std::env::var_os("XT_DIRECT_CALLER").is_some() {
        println!("ready {} view-v1", slot.id);
    } else {
        print!("{line}");
    }
    Ok(())
}

mod shared;
pub(super) use shared::{Session, allows, sessions};

pub struct Host {
    _pty: crosstown::Terminal,
    _live: File,
    writer: Option<thread::JoinHandle<io::Result<()>>>,
}

impl Host {
    pub fn open(slot: &Slot, cmd: &mut Command, ports: &[u16], session: Option<&Session>) -> Result<Self> {
        let dir = directory(slot);
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let live = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(dir.join("live"))?;
        ensure!(lock(&live)?, "terminal already running");
        if let Ok(caller) = std::env::var("XT_DIRECT_CALLER") {
            super::marker(&dir.join("caller"), &caller)?;
        }
        if let Some(session) = session {
            super::marker(&dir.join("session"), &serde_json::to_string(session)?)?;
        }
        if !ports.is_empty() {
            super::marker(&dir.join("ports"), &serde_json::to_string(ports)?)?;
        }
        let mut log = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join("log"))?;
        let pty = crosstown::host_pty(cmd, dir)?;
        // SAFETY: the worker is a new session leader, and stdout is its
        // PTY slave. The startup pipe stays on fd 0 until the gate opens.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(1, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut input = pty.master.try_clone()?;
        let writer = thread::spawn(move || {
            let mut bytes = [0; 16384];
            loop {
                match input.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(n) => log.write_all(&bytes[..n])?,
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            log.flush()
        });
        Ok(Self { _pty: pty, _live: live, writer: Some(writer) })
    }

    pub fn ready(&self, slot: &Slot) -> Result<()> {
        writeln!(io::stdout(), "ready {}", slot.id)?;
        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        let writer = self.writer.take().context("terminal already ended")?;
        let until = Instant::now() + Duration::from_secs(5);
        while !writer.is_finished() {
            ensure!(Instant::now() < until, "terminal log still open");
            sleep(WAIT);
        }
        writer.join().map_err(|_| anyhow::anyhow!("terminal writer failed"))??;
        Ok(())
    }
}

pub fn input(slot: &Slot, sync: bool) -> Result<()> {
    let dir = directory(slot);
    check_caller(&dir)?;
    let guard = OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(dir.join("attach"))?;
    ensure!(lock(&guard)?, "terminal already attached");
    ensure!(slot.current()?.as_deref() == Some(&slot.id), "inactive terminal");
    crosstown::host_input(dir, sync)
}

/// The client has validated the receipt and copied the entire transcript.
/// Never delete a live terminal or a different run's transcript.
pub fn acknowledge(slot: &Slot) -> Result<()> {
    let receipt: serde_json::Value =
        serde_json::from_slice(&fs::read(slot.dir().join(format!("receipt-{}", slot.id)))?)?;
    ensure!(receipt["run"] == slot.id && receipt["workspace"] == slot.workspace, "wrong terminal receipt");
    let dir = directory(slot);
    if dir.try_exists()? {
        check_caller(&dir)?;
        ensure!(receipt["terminal_bytes"] == length(slot)?, "wrong terminal length");
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}

pub fn follow(slot: &Slot, offset: u64) -> Result<()> {
    let dir = directory(slot);
    check_caller(&dir)?;
    let mut log = File::open(dir.join("log"))?;
    let owner = OpenOptions::new().read(true).write(true).open(dir.join("live"))?;
    ensure!(offset <= log.metadata()?.len(), "terminal log truncated");
    log.seek(SeekFrom::Start(offset))?;
    let receipt = slot.dir().join(format!("receipt-{}", slot.id));
    let mut gone = None;
    let mut out = io::stdout().lock();
    let mut bytes = [0; 16384];
    loop {
        let complete = receipt.try_exists()?;
        let n = log.read(&mut bytes)?;
        if n > 0 {
            out.write_all(&bytes[..n])?;
            out.flush()?;
            continue;
        }
        if complete {
            return Ok(());
        }
        if lock(&owner)? {
            let since = gone.get_or_insert_with(Instant::now);
            ensure!(since.elapsed() < Duration::from_secs(2), "terminal lost its supervisor");
        }
        // A detached or disconnected follower is never a stop request.
        let mut fd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        // SAFETY: fd names the SSH control pipe for this process.
        if unsafe { libc::poll(&mut fd, 1, 40) } > 0 {
            return Ok(());
        }
    }
}

// This process serves exactly one SSH channel. Stop copying when the
// terminal ends even if a client keeps the TCP connection open.
pub fn port(slot: &Slot, number: u16) -> Result<()> {
    use std::net::{Ipv4Addr, Shutdown, TcpStream};
    let dir = directory(slot);
    check_caller(&dir)?;
    let ports: Vec<u16> = serde_json::from_slice(&fs::read(dir.join("ports"))?)?;
    ensure!(number != 0 && ports.contains(&number), "undeclared session port");
    let owner = OpenOptions::new().read(true).write(true).open(dir.join("live"))?;
    ensure!(slot.current()?.as_deref() == Some(&slot.id) && !lock(&owner)?, "inactive session");
    let mut tcp = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, number).into(), Duration::from_secs(3))?;
    let mut input = tcp.try_clone()?;
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut input);
        let _ = input.shutdown(Shutdown::Write);
    });
    let writer = thread::spawn(move || -> io::Result<()> {
        use std::os::fd::AsFd;
        let mut out = File::from(io::stdout().as_fd().try_clone_to_owned()?);
        let mut buf = [0; 32768];
        loop {
            let n = tcp.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            out.write_all(&buf[..n])?;
            out.flush()?;
        }
    });
    while !writer.is_finished() {
        if lock(&owner)? {
            return Ok(());
        }
        sleep(WAIT);
    }
    writer.join().map_err(|_| anyhow::anyhow!("port writer failed"))??;
    Ok(())
}
