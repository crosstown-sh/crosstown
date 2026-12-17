//! The image runs this endpoint once as a dedicated guest user in /xt.
//! It speaks only on its supplied streams and never powers off the host.
use super::wire::{self, Request};
use crate::{command::quote, overflow::safe_parent, results, worker_container};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::Path,
    process::{Command, Stdio},
};

fn frame(tag: u8, bytes: &[u8]) -> Result<()> {
    ensure!(!bytes.is_empty() && bytes.len() <= wire::CHUNK, "invalid output length");
    let mut stream = io::stdout().lock();
    stream.write_all(&[tag])?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(bytes)?;
    stream.flush()?;
    Ok(())
}

fn unpack(req: &Request, src: &Path, mut input: impl Read) -> Result<()> {
    let Some(commit) = &req.commit else {
        ensure!(req.bytes == 0 && req.rel.is_empty(), "unexpected source data");
        return Ok(());
    };
    ensure!(matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()), "invalid commit");
    ensure!((1..=wire::MAX_PACK).contains(&req.bytes), "invalid source pack length");
    let mut file = tempfile::tempfile()?;
    ensure!(io::copy(&mut input.by_ref().take(req.bytes), &mut file)? == req.bytes, "short VM source pack");
    file.rewind()?;
    let git = |args: &[&str], stdin: Stdio| -> Result<()> {
        let status = Command::new("git")
            .current_dir(src)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
            .env("HOME", "/var/empty")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        ensure!(status.success(), "VM git {} failed", args[0]);
        Ok(())
    };
    let format = if commit.len() == 64 { "sha256" } else { "sha1" };
    git(&["init", "--template=", &format!("--object-format={format}")], Stdio::null())?;
    git(&["index-pack", "--stdin"], file.into())?;
    git(&["checkout", "-q", "--detach", commit], Stdio::null())
}

fn supervise(child: &mut std::process::Child) -> Result<i32> {
    use crate::proc;
    let mut stdout = child.stdout.take().context("no guest stdout")?;
    let mut stderr = child.stderr.take().context("no guest stderr")?;
    let mut fds = [proc::pipe(&stdout, libc::POLLIN)?, proc::pipe(&stderr, libc::POLLIN)?];
    let mut streams: [(&mut dyn Read, u8); 2] = [(&mut stdout, wire::OUT), (&mut stderr, wire::ERR)];
    let mut buf = [0; wire::CHUNK];
    let mut status = None;
    let mut drained = 0;
    loop {
        if status.is_none() {
            status = proc::reap_group(child)?;
        }
        // Drain output buffered before exit. A detached grandchild retaining
        // a pipe cannot keep this disposable guest alive indefinitely.
        let wait = if status.is_some() { 0 } else { 25 };
        // SAFETY: both streams remain owned for the entire poll.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, wait) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        if let Some(exit) = status
            && (n == 0 || drained >= 4 << 20)
        {
            return Ok(exit.code().unwrap_or_else(|| 128 + exit.signal().unwrap_or(0)));
        }
        for (fd, (stream, tag)) in fds.iter_mut().zip(&mut streams) {
            if fd.revents == 0 {
                continue;
            }
            match stream.read(&mut buf) {
                Ok(0) => fd.fd = -1,
                Ok(count) => {
                    frame(*tag, &buf[..count])?;
                    if status.is_some() {
                        drained += count;
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => (),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn execute(req: &Request, base: &Path, src: &Path) -> Result<i32> {
    let cwd = safe_parent(src, Path::new(&req.rel), false)?;
    let path = |p: &Path| p.to_str().map(quote).context("guest directory must be UTF-8");
    let mut script = format!("set -a\n{}set +a\nexport XT_ROOT={}\n", req.script, path(src)?);
    if let Some(setup) = &req.setup {
        let env = base.join("setup-env");
        File::create_new(&env)?;
        script.push_str(&format!(
            "export XT_ENV={}\n/bin/sh -c {} || exit 125\nset -a\n. \"$XT_ENV\" || exit 125\nset +a\nunset XT_ENV\n",
            path(&env)?,
            quote(setup)
        ));
    }
    script.push_str(&format!("cd {} || exit 125\nexec /bin/sh -c {}\n", path(&cwd)?, quote(&req.line)));
    let launch = base.join("launch");
    File::create_new(&launch)?.write_all(script.as_bytes())?;
    let mut child = Command::new("/bin/sh")
        .arg(launch)
        .process_group(0)
        .current_dir(src)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = supervise(&mut child);
    if result.is_err() {
        crate::proc::terminate(&mut child);
    }
    result
}

fn collect(enabled: bool, make: impl FnOnce() -> Result<File>) -> Result<Option<File>> {
    if !enabled {
        return Ok(None);
    }
    match make() {
        Ok(mut file) => {
            file.rewind()?;
            Ok(Some(file))
        }
        Err(err) => {
            frame(wire::ERR, format!("xt: guest collection failed: {err:#}\n").as_bytes())?;
            Ok(None)
        }
    }
}

fn serve() -> Result<()> {
    let base = std::env::current_dir()?;
    let src = base.join("src");
    fs::create_dir(&src)?;
    fs::create_dir(base.join("cache"))?;
    io::stdout().write_all(wire::READY)?;
    io::stdout().flush()?;
    let mut input = io::stdin().lock();
    let mut n = [0; 4];
    input.read_exact(&mut n)?;
    let n = u32::from_be_bytes(n) as usize;
    ensure!(n <= wire::MAX_HEADER, "oversized request");
    let mut body = vec![0; n];
    input.read_exact(&mut body)?;
    let req: Request = serde_json::from_slice(&body)?;
    ensure!(crate::config::valid_name(&req.run) && req.fetch.len() <= 128, "invalid guest request");
    req.results.offline()?;
    unpack(&req, &src, input)?;
    let code = execute(&req, &base, &src)?;
    let results = collect(req.results.enabled(), || {
        let cwd = safe_parent(&src, Path::new(&req.rel), false)?;
        results::pack(tempfile::tempfile()?, &cwd, &req.results, &req.run, code)
    })?;
    let fetch = collect(!req.fetch.is_empty(), || {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fetch.zip");
        worker_container::stage(&src, &req.rel, &req.fetch, &path)?;
        Ok(File::open(path)?)
    })?;
    let len = |f: &Option<File>| -> io::Result<u64> {
        Ok(f.as_ref().map(File::metadata).transpose()?.map_or(0, |m| m.len()))
    };
    let exit = wire::Exit { run: req.run, code, results: len(&results)?, fetch: len(&fetch)? };
    frame(wire::EXIT, &serde_json::to_vec(&exit)?)?;
    let mut out = io::stdout().lock();
    for mut file in [results, fetch].into_iter().flatten() {
        io::copy(&mut file, &mut out)?;
    }
    out.flush()?;
    Ok(())
}

pub fn guest() -> Result<i32> {
    if let Err(e) = serve() {
        let _ = frame(wire::ERR, format!("xt: guest failed: {e:#}\n").as_bytes());
        let _ = frame(wire::FAIL, b"guest failure");
        return Err(e);
    }
    Ok(0)
}
