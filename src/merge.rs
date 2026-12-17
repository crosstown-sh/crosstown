//! Coalesce only provably matching, noninteractive invocations. The key and
//! transcript live in memory for this daemon generation only.
use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        net::UnixStream,
    },
    path::Path,
    sync::{
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Result, bail, ensure};
use ring::digest::{Context, SHA256};

use crate::{classify::Class, signals::Signals};

const CHUNK: usize = 16 * 1024;
const HISTORY: usize = 8 * 1024 * 1024;
const OUT: u8 = 1;
const ERR: u8 = 2;
const EXIT: u8 = 3;

struct Digest {
    hash: Context,
    bytes: u64,
    entries: u32,
    deadline: Instant,
}

impl Digest {
    fn part(&mut self, b: &[u8]) {
        self.hash.update(&(b.len() as u64).to_be_bytes());
        self.hash.update(b);
    }

    // Include ignored files, untracked files and Git state. Refuse to
    // coalesce rather than silently omit unreadable or unstable inputs.
    fn tree(&mut self, dir: &Path, depth: u32) -> Option<()> {
        if depth > 64 || Instant::now() > self.deadline {
            return None;
        }
        let mut entries = Vec::new();
        for e in fs::read_dir(dir).ok()? {
            self.entries = self.entries.checked_sub(1)?;
            entries.push(e.ok()?.path());
        }
        entries.sort();
        for path in entries {
            if Instant::now() > self.deadline {
                return None;
            }
            self.part(path.as_os_str().as_encoded_bytes());
            let meta = path.symlink_metadata().ok()?;
            self.part(&meta.mode().to_be_bytes());
            if meta.is_dir() {
                self.tree(&path, depth + 1)?;
                continue;
            }
            if !meta.is_file() {
                return None;
            }
            self.bytes = self.bytes.checked_sub(meta.len())?;
            let mut file =
                OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path).ok()?;
            let mut remaining = meta.len();
            self.part(&remaining.to_be_bytes());
            let mut chunk = vec![0; CHUNK];
            while remaining > 0 {
                let n = file.read(&mut chunk).ok()?;
                if n == 0 || Instant::now() > self.deadline {
                    return None;
                }
                remaining = remaining.checked_sub(n as u64)?;
                self.hash.update(&chunk[..n]);
            }
            let after = file.metadata().ok()?;
            if meta.ino() != after.ino()
                || meta.dev() != after.dev()
                || meta.len() != after.len()
                || meta.modified().ok()? != after.modified().ok()?
            {
                return None;
            }
        }
        Some(())
    }
}

pub(crate) fn streams() -> bool {
    // SAFETY: fstat is given a writable stat and never takes ownership.
    let info = |fd| unsafe {
        let mut s = std::mem::zeroed::<libc::stat>();
        (libc::fstat(fd, &mut s) == 0).then_some(s)
    };
    let Ok(null) = fs::metadata("/dev/null") else { return false };
    info(0).is_some_and(|s| s.st_mode & libc::S_IFMT == libc::S_IFCHR && s.st_rdev as u64 == null.rdev())
        && [1, 2].into_iter().all(|fd| info(fd).is_some_and(|s| s.st_mode & libc::S_IFMT == libc::S_IFIFO))
}

pub fn identity(
    root: &Path,
    cwd: &Path,
    argv: &[OsString],
    path: &OsStr,
    class: Class,
    salt: &str,
    save_output: bool,
) -> Option<String> {
    if crate::identity::agent::present()
        || std::env::var_os("XT_NO_MERGE").is_some()
        || !streams()
        || !root.join(".git").is_dir()
        || root.join(".jj").symlink_metadata().is_ok()
        || class == Class::Pass
        || crate::overflow::writes_tree(argv)
    {
        return None;
    }
    let mut d = Digest {
        hash: Context::new(&SHA256),
        bytes: 64 * 1024 * 1024,
        entries: 8192,
        deadline: Instant::now() + Duration::from_millis(350),
    };
    d.part(salt.as_bytes());
    // A member can change capture while a shared command is active.
    // Do not join a caller to an execution with a different log policy.
    d.part(&[u8::from(save_output)]);
    d.part(cwd.as_os_str().as_encoded_bytes());
    d.part(class.name().as_bytes());
    d.part(&(argv.len() as u64).to_be_bytes());
    for arg in argv {
        d.part(arg.as_encoded_bytes());
    }
    let exe = fs::metadata(argv.first()?).ok()?;
    for n in [exe.dev(), exe.ino(), exe.len(), exe.ctime() as u64, exe.ctime_nsec() as u64] {
        d.part(&n.to_be_bytes());
    }
    let mut vars = std::env::vars_os().collect::<Vec<_>>();
    vars.sort();
    d.part(&(vars.len() as u64).to_be_bytes());
    for (key, value) in vars {
        d.part(key.as_encoded_bytes());
        let effective = if key == "PATH" { path } else { value.as_os_str() };
        d.part(effective.as_encoded_bytes());
    }
    d.tree(root, 0)?;
    Some(d.hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

// The publisher always has its own copy of both output streams. A broken
// relay can lose a follower, but must never restart or kill the original.
#[derive(Clone)]
pub struct Publisher {
    relay: Arc<Mutex<Option<UnixStream>>>,
    log: Option<Arc<Mutex<fs::File>>>,
}

impl Publisher {
    pub fn new(socket: UnixStream) -> Self {
        Self { relay: Arc::new(Mutex::new(Some(socket))), log: None }
    }

    // Capture is independent of coalescing. Keep both output pipes inherited
    // when neither the caller nor a follower needs a copy.
    pub fn with_log(relay: Option<Self>, file: Option<fs::File>) -> Option<Self> {
        let Some(file) = file else { return relay };
        let mut publisher = relay.unwrap_or_else(|| Self { relay: Arc::default(), log: None });
        publisher.log = Some(Arc::new(Mutex::new(file)));
        Some(publisher)
    }

    fn send(&self, tag: u8, bytes: &[u8]) {
        let Ok(mut dest) = self.relay.lock() else {
            return;
        };
        let Some(s) = dest.as_mut() else {
            return;
        };
        let len = (bytes.len() as u16).to_be_bytes();
        if s.write_all(&[tag, len[0], len[1]]).and_then(|_| s.write_all(bytes)).is_err() {
            let _ = s.shutdown(std::net::Shutdown::Write);
            dest.take();
        }
    }

    pub fn finish(&self, code: i32) {
        self.send(EXIT, &code.to_be_bytes());
    }

    pub fn tee(&self, mut from: impl Read + Send + 'static, err: bool) -> JoinHandle<()> {
        let publisher = self.clone();
        thread::spawn(move || {
            let mut buf = [0; CHUNK];
            loop {
                let n = match from.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                if write_output(err, &buf[..n]).is_err() {
                    break;
                }
                if let Some(log) = &publisher.log
                    && let Ok(mut file) = log.lock()
                {
                    // An optional copy must never turn a completed tool into
                    // a failure or cause its command to be replayed.
                    let _ = file.write_all(&buf[..n]);
                }
                publisher.send(if err { ERR } else { OUT }, &buf[..n]);
            }
        })
    }
}

fn write_output(err: bool, bytes: &[u8]) -> io::Result<()> {
    if err {
        io::stderr().lock().write_all(bytes)
    } else {
        let mut out = io::stdout().lock();
        out.write_all(bytes)?;
        out.flush()
    }
}

fn read_bytes(stream: &mut impl Read, mut bytes: &mut [u8], signals: &Signals) -> Result<bool> {
    while !bytes.is_empty() {
        if signals.stop().is_some() {
            return Ok(false);
        }
        match stream.read(bytes) {
            Ok(0) => bail!("shared run disconnected without an exit receipt"),
            Ok(n) => bytes = &mut bytes[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

pub fn follow(stream: &mut impl Read, signals: &Signals) -> Result<Option<i32>> {
    let mut data = [0; CHUNK];
    loop {
        let mut header = [0; 3];
        if !read_bytes(stream, &mut header, signals)? {
            return Ok(None);
        }
        let n = u16::from_be_bytes([header[1], header[2]]) as usize;
        ensure!(n <= CHUNK, "oversized shared output");
        if !read_bytes(stream, &mut data[..n], signals)? {
            return Ok(None);
        }
        match header[0] {
            EXIT if n == 4 => return Ok(Some(i32::from_be_bytes(data[..4].try_into()?))),
            OUT | ERR => write_output(header[0] == ERR, &data[..n])?,
            _ => bail!("invalid shared output"),
        }
    }
}

/// The daemon receives a byte stream, so a late join can replay an exact
/// prefix even if the latest frame has not yet arrived in full.
#[derive(Default)]
pub struct Relay {
    history: Vec<Arc<[u8]>>,
    bytes: usize,
    live: Vec<SyncSender<Arc<[u8]>>>,
}

impl Relay {
    pub fn available(&self) -> bool {
        self.live.len() < 64 && self.open()
    }
    fn open(&self) -> bool {
        self.bytes <= HISTORY && self.history.len() < 16384
    }
    pub fn push(&mut self, bytes: &[u8]) {
        let chunk: Arc<[u8]> = bytes.into();
        self.bytes = self.bytes.saturating_add(chunk.len());
        if self.open() {
            self.history.push(chunk.clone());
        } else {
            self.bytes = HISTORY + 1;
            self.history.clear();
        }
        self.live.retain(|tx| tx.try_send(chunk.clone()).is_ok());
    }
    pub fn attach(&mut self, mut socket: UnixStream) -> Result<()> {
        ensure!(self.available(), "shared output no longer replayable");
        let prefix = self.history.clone();
        let (tx, rx) = mpsc::sync_channel::<Arc<[u8]>>(256);
        socket.set_nonblocking(false)?;
        socket.set_write_timeout(Some(Duration::from_secs(5)))?;
        thread::Builder::new().name("xtd-output".into()).spawn(move || {
            for data in prefix.into_iter().chain(rx) {
                if socket.write_all(&data).is_err() {
                    break;
                }
            }
        })?;
        self.live.push(tx);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exceeding_either_limit_permanently_closes_replay() {
        let mut r = Relay::default();
        for _ in 0..16390 {
            r.push(b"a");
        }
        assert!(!r.available() && r.history.is_empty());
        let mut r = Relay::default();
        for _ in 0..HISTORY / CHUNK {
            r.push(&[0; CHUNK]);
        }
        assert!(r.available());
        r.push(b"overflow");
        assert!(!r.available() && r.history.is_empty());
    }
}
