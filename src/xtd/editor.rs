//! SSH inside one authenticated worker channel. Never listen on a socket.
//! Channel creation is gated by the pinned worker, SSH allowlist and live
//! signed lease. The SSH username cannot select a different OS account.
use super::{lease::Editor, supervisor};
use anyhow::{Context, Result, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use russh::{
    Channel, ChannelId,
    keys::{PrivateKey, ssh_key::private::Ed25519Keypair},
    server::{self, ChannelOpenHandle, Msg, Session},
};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, unix::AsyncFd},
    net::TcpStream,
    task::JoinHandle,
    time::{sleep, timeout},
};
use zeroize::Zeroizing;

fn host_key(root: &Path) -> Result<PrivateKey> {
    let dir = root.join("run");
    let path = dir.join("ssh-host-key");
    let mut seed = Zeroizing::new([0; 32]);
    if !path.try_exists()? {
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        SystemRandom::new().fill(&mut *seed).map_err(|_| anyhow::anyhow!("SSH host key generation failed"))?;
        tmp.write_all(&*seed)?;
        tmp.as_file().sync_all()?;
        if let Err(e) = tmp.persist_noclobber(&path)
            && e.error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e.error.into());
        }
    }
    let mut key = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let m = key.metadata()?;
    // SAFETY: geteuid takes no arguments.
    ensure!(
        m.is_file()
            && m.len() == 32
            && m.nlink() == 1
            && m.mode() & 0o077 == 0
            && m.uid() == unsafe { libc::geteuid() },
        "invalid private SSH host key"
    );
    key.read_exact(&mut *seed)?;
    Ok(Ed25519Keypair::from_seed(&seed).into())
}

pub(super) fn serve(root: &Path, id: &str, temporary: bool) -> Result<i32> {
    let (guard, cwd) = Editor::enter(root, id, temporary)?;
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        signal_hook::flag::register(sig, stop.clone())?;
    }
    let config = server::Config {
        keys: vec![host_key(root)?],
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        ..Default::default()
    };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let result = rt.block_on(async {
        let serve = async {
            let stream = tokio::io::join(tokio::io::stdin(), tokio::io::stdout());
            let handler = Endpoint { cwd, channels: HashMap::new() };
            timeout(Duration::from_secs(15), server::run_stream(Arc::new(config), stream, handler)).await??.await?;
            Ok(0)
        };
        let monitor = async {
            loop {
                sleep(Duration::from_millis(500)).await;
                if stop.load(Ordering::Relaxed) {
                    return Ok(0);
                }
                guard.check()?;
            }
        };
        tokio::select! {r=serve=>r,r=monitor=>r}
    });
    // Drop all channel tasks and their guarded children before unlocking.
    // A pending blocking stdin read must not delay cancellation.
    rt.shutdown_background();
    drop(guard);
    result
}

struct Endpoint {
    cwd: PathBuf,
    channels: HashMap<ChannelId, Connection>,
}
const LIMIT: usize = 32;
#[derive(Default)]
struct Connection {
    pending: Option<Channel<Msg>>,
    terminal: Option<(String, [u8; 4])>,
    master: Option<File>,
    task: Option<JoinHandle<()>>,
}
impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

fn size(cols: u32, rows: u32) -> [u8; 4] {
    let [a, b] = (rows.clamp(1, 65535) as u16).to_be_bytes();
    let [c, d] = (cols.clamp(1, 65535) as u16).to_be_bytes();
    [a, b, c, d]
}

impl server::Handler for Endpoint {
    type Error = anyhow::Error;
    async fn auth_none(&mut self, _: &str) -> Result<server::Auth> {
        // Authentication was completed outside this stream, before the
        // helper could start. No passwords, agent or user key forwarding.
        Ok(server::Auth::Accept)
    }
    async fn channel_open_session(
        &mut self,
        ch: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<()> {
        if self.channels.len() < LIMIT {
            let mut connection = Connection::default();
            let id = ch.id();
            connection.pending = Some(ch);
            self.channels.insert(id, connection);
            reply.accept().await;
        }
        Ok(())
    }
    async fn channel_close(&mut self, id: ChannelId, _: &mut Session) -> Result<()> {
        self.channels.remove(&id);
        Ok(())
    }
    async fn channel_open_direct_tcpip(
        &mut self,
        ch: Channel<Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<()> {
        if self.channels.len() >= LIMIT || !(1..=65535).contains(&port) {
            return Ok(());
        }
        let ip = match host {
            "localhost" | "127.0.0.1" => "127.0.0.1",
            "::1" => "::1",
            _ => return Ok(()),
        };
        if let Ok(Ok(mut socket)) = timeout(Duration::from_secs(3), TcpStream::connect((ip, port as u16))).await {
            let id = ch.id();
            reply.accept().await;
            let mut connection = Connection::default();
            connection.task = Some(tokio::spawn(async move {
                let mut stream = ch.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut socket).await;
            }));
            self.channels.insert(id, connection);
        }
        Ok(())
    }
    async fn pty_request(
        &mut self,
        id: ChannelId,
        term: &str,
        w: u32,
        h: u32,
        _: u32,
        _: u32,
        _: &[(russh::Pty, u32)],
        s: &mut Session,
    ) -> Result<()> {
        if let Some(c) = self.channels.get_mut(&id)
            && c.pending.is_some()
            && c.terminal.is_none()
            && term.len() <= 128
            && term.bytes().all(|b| b.is_ascii_graphic())
        {
            c.terminal = Some((term.into(), size(w, h)));
            s.channel_success(id)?;
        } else {
            s.channel_failure(id)?;
        }
        Ok(())
    }
    async fn window_change_request(
        &mut self,
        id: ChannelId,
        w: u32,
        h: u32,
        _: u32,
        _: u32,
        s: &mut Session,
    ) -> Result<()> {
        if let Some(c) = self.channels.get_mut(&id)
            && let Some((_, dims)) = &mut c.terminal
        {
            *dims = size(w, h);
            if let Some(master) = &c.master {
                crosstown::resize_pty(master, *dims);
            }
            s.channel_success(id)?;
        } else {
            s.channel_failure(id)?;
        }
        Ok(())
    }
    async fn env_request(&mut self, id: ChannelId, _: &str, _: &str, s: &mut Session) -> Result<()> {
        s.channel_failure(id)?;
        Ok(())
    }
    async fn shell_request(&mut self, id: ChannelId, s: &mut Session) -> Result<()> {
        self.start(id, Command::new("/bin/sh"), s)
    }
    async fn exec_request(&mut self, id: ChannelId, data: &[u8], s: &mut Session) -> Result<()> {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(std::ffi::OsStr::from_bytes(data));
        self.start(id, cmd, s)
    }
    async fn subsystem_request(&mut self, id: ChannelId, name: &str, s: &mut Session) -> Result<()> {
        if name == "sftp"
            && let Some(path) =
                ["/usr/libexec/sftp-server", "/usr/lib/openssh/sftp-server", "/usr/libexec/openssh/sftp-server"]
                    .into_iter()
                    .find(|path| Path::new(path).is_file())
        {
            return self.start(id, Command::new(path), s);
        }
        s.channel_failure(id)?;
        Ok(())
    }
}

impl Endpoint {
    fn start(&mut self, id: ChannelId, mut cmd: Command, s: &mut Session) -> Result<()> {
        let Some(c) = self.channels.get_mut(&id) else {
            s.channel_failure(id)?;
            return Ok(());
        };
        let Some(ch) = c.pending.take() else {
            s.channel_failure(id)?;
            return Ok(());
        };
        cmd.current_dir(&self.cwd).env_remove("XT_DIRECT_CALLER").env("SHELL", "/bin/sh");
        let pty = if let Some((term, dims)) = &c.terminal {
            let (master, slave) = crosstown::pty_pair()?;
            crosstown::resize_pty(&master, *dims);
            c.master = Some(master.try_clone()?);
            // SAFETY: master is an owned, freshly opened terminal.
            ensure!(
                unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == 0,
                "nonblocking PTY unavailable"
            );
            cmd.env("TERM", term).stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
            // SAFETY: only async-signal-safe session and tty operations.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            // SAFETY: AsyncFd exclusively owns the File until deregistration.
            Some(unsafe { AsyncFd::register(master)? })
        } else {
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
            None
        };
        let child = Group(Some(cmd.spawn()?));
        s.channel_success(id)?;
        c.task = Some(tokio::spawn(async move {
            let (mut rx, tx) = ch.split();
            let mut reader = rx.make_reader();
            let mut out = tx.make_writer();
            let mut err = tx.make_writer_ext(Some(1));
            let code = run(child, pty, &mut reader, &mut out, &mut err).await.unwrap_or(125);
            let _ = tx.exit_status(code).await;
            let _ = tx.eof().await;
            let _ = tx.close().await;
        }));
        Ok(())
    }
}

// No saved PIDs. Reap only after signalling the still-owned group.
struct Group(Option<Child>);
impl Group {
    fn finish(&mut self) -> io::Result<u32> {
        let mut child = self.0.take().unwrap();
        // SAFETY: this supervisor exclusively owns the unreaped leader.
        unsafe {
            libc::killpg(child.id() as i32, libc::SIGKILL);
        }
        let status = child.wait()?;
        Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)) as u32)
    }
    async fn wait(&mut self) -> io::Result<u32> {
        while !supervisor::exited(self.0.as_ref().unwrap().id() as i32)? {
            sleep(Duration::from_millis(25)).await;
        }
        self.finish()
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        if self.0.is_some() {
            let _ = self.finish();
        }
    }
}

async fn run(
    mut child: Group,
    pty: Option<AsyncFd<File>>,
    input: &mut (impl tokio::io::AsyncRead + Unpin),
    out: &mut (impl tokio::io::AsyncWrite + Unpin),
    err: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<u32> {
    if let Some(tty) = pty {
        let send = async {
            let mut buf = [0; 8192];
            loop {
                let n = input.read(&mut buf).await?;
                // Deliver canonical EOF without echoing a synthetic ^D into
                // the command's output. No more SSH input can follow EOF.
                if n == 0 {
                    let fd = tty.get_ref().as_raw_fd();
                    // SAFETY: the master and termios storage remain live.
                    unsafe {
                        let mut term = std::mem::zeroed::<libc::termios>();
                        if libc::tcgetattr(fd, &mut term) == 0 {
                            term.c_lflag &= !libc::ECHO;
                            libc::tcsetattr(fd, libc::TCSANOW, &term);
                        }
                    }
                }
                let mut data = if n == 0 { &[4][..] } else { &buf[..n] };
                while !data.is_empty() {
                    let sent = tty.async_io(tokio::io::Interest::WRITABLE, |mut f| f.write(data)).await?;
                    ensure!(sent > 0, "terminal closed");
                    data = &data[sent..];
                }
                if n == 0 {
                    return Ok::<(), anyhow::Error>(());
                }
            }
        };
        let receive = async {
            let mut buf = [0; 8192];
            loop {
                match tty.async_io(tokio::io::Interest::READABLE, |mut f| f.read(&mut buf)).await {
                    Ok(0) => break,
                    Ok(n) => out.write_all(&buf[..n]).await?,
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                    Err(e) => return Err(e),
                }
            }
            Ok::<(), io::Error>(())
        };
        let done = async { tokio::try_join!(child.wait(), receive) };
        tokio::pin!(done);
        let (code, ()) = tokio::select! {r=&mut done=>r,_=send=>done.await}?;
        return Ok(code);
    }
    let c = child.0.as_mut().unwrap();
    let mut stdin = tokio::process::ChildStdin::from_std(c.stdin.take().context("missing stdin")?)?;
    let mut stdout = tokio::process::ChildStdout::from_std(c.stdout.take().context("missing stdout")?)?;
    let mut stderr = tokio::process::ChildStderr::from_std(c.stderr.take().context("missing stderr")?)?;
    let send = async move {
        let _ = tokio::io::copy(input, &mut stdin).await;
    };
    let done =
        async { tokio::try_join!(child.wait(), tokio::io::copy(&mut stdout, out), tokio::io::copy(&mut stderr, err)) };
    tokio::pin!(done);
    let (code, _, _) = tokio::select! {r=&mut done=>r,_=send=>done.await}?;
    Ok(code)
}
