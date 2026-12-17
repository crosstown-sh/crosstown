//! One job on a dedicated, ordered byte stream. The guest cannot open
//! another channel or make host requests. Frame and archive sizes are
//! checked before allocating or writing any guest-provided bytes.
use super::{Job, engine::Guest};
use crate::{proc, results, worker_container};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    process::{ChildStdout, Command},
    time::{Duration, Instant},
};

pub(super) const READY: &[u8; 8] = b"XTVM1\n\r\n";
pub(super) const MAX_HEADER: usize = 1 << 20;
pub(super) const MAX_PACK: u64 = 8 << 30;
pub(super) const CHUNK: usize = 32768;
pub(super) const OUT: u8 = 1;
pub(super) const ERR: u8 = 2;
pub(super) const EXIT: u8 = 3;
pub(super) const FAIL: u8 = 4;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub run: String,
    pub commit: Option<String>,
    pub bytes: u64,
    pub rel: String,
    pub script: String,
    pub setup: Option<String>,
    pub line: String,
    pub fetch: Vec<String>,
    pub results: results::Spec,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Exit {
    pub run: String,
    pub code: i32,
    pub results: u64,
    pub fetch: u64,
}

pub(super) struct Reply {
    pub code: i32,
    pub results: Option<File>,
    pub fetch: Option<File>,
}

pub(super) fn prepare(job: &Job) -> Result<(Vec<u8>, Option<File>)> {
    ensure!(job.env.secrets.is_empty() && job.env.provider_secrets.is_none(), "no secrets in offline VM jobs");
    job.results.offline()?;
    let request = Request {
        run: job.id.to_owned(),
        commit: None,
        bytes: 0,
        rel: job.rel.to_owned(),
        script: job.env.script(),
        setup: job.target.setup.clone(),
        line: job.line.to_owned(),
        fetch: job.fetch.to_vec(),
        results: job.results.clone(),
    };
    let source = if job.no_source {
        None
    } else {
        Some((
            job.repo.context("missing VM repository")?.object_root(),
            job.snapshot.context("missing VM snapshot")?.commit.as_str(),
        ))
    };
    prepare_payload(request, source, &job.state.root, job.deadline)
}

pub(super) fn prepare_payload(
    mut request: Request,
    snapshot: Option<(&std::path::Path, &str)>,
    dir: &std::path::Path,
    deadline: Option<Instant>,
) -> Result<(Vec<u8>, Option<File>)> {
    let mut source = None;
    if let Some((root, commit)) = snapshot {
        let mut revisions = tempfile::tempfile()?;
        writeln!(revisions, "{commit}")?;
        revisions.rewind()?;
        let mut pack = tempfile::tempfile_in(dir)?;
        let mut git = Command::new("git");
        git.current_dir(root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
            .env("HOME", "/var/empty")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["--no-replace-objects", "pack-objects", "--revs", "--stdout", "--quiet", "--threads=1"]);
        let mut sink = Command::new("/bin/cat");
        sink.env_clear().stdout(pack.try_clone()?);
        proc::pipeline_from(&mut git, revisions.into(), &mut sink, deadline)?;
        request.bytes = pack.metadata()?.len();
        ensure!((1..=MAX_PACK).contains(&request.bytes), "VM source pack exceeds 8 GiB");
        request.commit = Some(commit.to_owned());
        pack.rewind()?;
        source = Some(pack);
    }
    let header = serde_json::to_vec(&request)?;
    ensure!(header.len() <= MAX_HEADER, "VM request too large");
    Ok((header, source))
}

pub(super) struct Channel<'a> {
    pub id: &'a str,
    pub deadline: Option<Instant>,
    pub results: bool,
    pub fetch: bool,
    pub log: Option<&'a std::sync::Mutex<File>>,
}

struct Reader {
    from: ChildStdout,
    poll: libc::pollfd,
    until: Option<Instant>,
}

impl Reader {
    fn read(&mut self, mut dst: &mut [u8]) -> Result<()> {
        while !dst.is_empty() {
            proc::check(self.until)?;
            match self.from.read(dst) {
                Ok(0) => bail!("VM channel ended before the complete reply"),
                Ok(n) => dst = &mut dst[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // SAFETY: one live descriptor for the duration of poll.
                    if unsafe { libc::poll(&mut self.poll, 1, 50) } < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() != io::ErrorKind::Interrupted {
                            return Err(err.into());
                        }
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn file(&mut self, len: u64) -> Result<Option<File>> {
        if len == 0 {
            return Ok(None);
        }
        let mut f = tempfile::tempfile()?;
        let mut left = len;
        let mut buf = [0; CHUNK];
        while left > 0 {
            let n = left.min(CHUNK as u64) as usize;
            self.read(&mut buf[..n])?;
            f.write_all(&buf[..n])?;
            left -= n as u64;
        }
        f.rewind()?;
        Ok(Some(f))
    }

    fn reply(&mut self, job: &Channel) -> Result<Reply> {
        let mut buf = [0; CHUNK];
        loop {
            let mut head = [0; 5];
            self.read(&mut head)?;
            let n = u32::from_be_bytes(head[1..].try_into()?) as usize;
            ensure!((1..=CHUNK).contains(&n), "invalid VM frame size");
            let bytes = &mut buf[..n];
            self.read(bytes)?;
            match head[0] {
                OUT | ERR => {
                    if head[0] == OUT {
                        let mut out = io::stdout().lock();
                        let _ = out.write_all(bytes).and_then(|_| out.flush());
                    } else {
                        let _ = io::stderr().lock().write_all(bytes);
                    }
                    if let Some(file) = job.log
                        && let Ok(mut log) = file.lock()
                    {
                        let _ = log.write_all(bytes);
                    }
                }
                FAIL => bail!("VM guest failed before a complete receipt"),
                EXIT => {
                    let exit: Exit = serde_json::from_slice(bytes)?;
                    ensure!(exit.run == job.id && (0..=255).contains(&exit.code), "wrong VM exit receipt");
                    ensure!(
                        exit.results <= results::MAX_ARCHIVE && (exit.results == 0 || job.results),
                        "unexpected VM results"
                    );
                    ensure!(
                        exit.fetch <= worker_container::MAX_FETCH && (exit.fetch == 0 || job.fetch),
                        "unexpected VM fetch"
                    );
                    return Ok(Reply {
                        code: exit.code,
                        results: self.file(exit.results)?,
                        fetch: self.file(exit.fetch)?,
                    });
                }
                _ => bail!("unknown VM frame"),
            }
        }
    }
}

pub(super) fn exchange(
    vm: &mut Guest,
    job: &Job,
    request: &[u8],
    source: Option<File>,
    ready: impl FnOnce() -> Result<()>,
) -> Result<Reply> {
    let channel = Channel {
        id: job.id,
        deadline: job.deadline,
        results: job.results.enabled(),
        fetch: !job.fetch.is_empty(),
        log: Some(&job.log),
    };
    exchange_to(vm, &channel, request, source, ready)
}

pub(super) fn exchange_to(
    vm: &mut Guest,
    job: &Channel,
    request: &[u8],
    source: Option<File>,
    ready: impl FnOnce() -> Result<()>,
) -> Result<Reply> {
    let from = vm.0.stdout.take().context("missing VM output")?;
    let poll = proc::pipe(&from, libc::POLLIN)?;
    let boot = Instant::now() + Duration::from_secs(120);
    let mut reader = Reader { from, poll, until: Some(job.deadline.map_or(boot, |d| d.min(boot))) };
    let mut hello = [0; 8];
    reader.read(&mut hello).context("waiting for VM guest")?;
    ensure!(&hello == READY, "incompatible VM guest");
    ready()?;
    reader.until = job.deadline;
    // A guest that stops reading must not leave the owner blocked on stdin.
    let transfer = || {
        let timeout = Instant::now() + Duration::from_secs(120);
        Some(job.deadline.map_or(timeout, |d| d.min(timeout)))
    };
    proc::feed(&mut vm.0, &(request.len() as u32).to_be_bytes(), transfer())?;
    proc::feed(&mut vm.0, request, transfer())?;
    if let Some(mut pack) = source {
        let mut buf = [0; CHUNK];
        loop {
            let n = pack.read(&mut buf)?;
            if n == 0 {
                break;
            }
            proc::feed(&mut vm.0, &buf[..n], transfer())?;
        }
    }
    reader.reply(job)
}
