//! Child processes xt waits on: each in a process group of its own, stopped
//! as a whole when xt is asked to stop or a deadline passes.

use std::{
    fmt,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::process::CommandExt,
    process::{Child, Command, ExitStatus, Output, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

use crate::signals::stopping;

/// Why xt stopped waiting before the work ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Halt {
    Stopped,
    TimedOut,
}

impl fmt::Display for Halt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Halt::Stopped => "stopped",
            Halt::TimedOut => "timed out",
        })
    }
}

impl std::error::Error for Halt {}

/// The Halt an error came from, if it came from one.
pub fn halt_of(err: &anyhow::Error) -> Option<Halt> {
    err.chain().find_map(|e| e.downcast_ref::<Halt>().copied())
}

/// Check for a stop or the deadline, without waiting.
pub fn check(deadline: Option<Instant>) -> Result<(), Halt> {
    check_wait(deadline, true)
}

/// Sleep, waking early for a stop or the deadline.
pub fn sleep(total: Duration, deadline: Option<Instant>) -> Result<(), Halt> {
    let end = Instant::now() + total;
    while Instant::now() < end {
        check(deadline)?;
        std::thread::sleep(Duration::from_millis(100).min(end.saturating_duration_since(Instant::now())));
    }
    check(deadline)
}

/// The leader's exit is visible before its PID can be reused. Reap only
/// after ending any background children left in the group.
pub fn reap_group(child: &mut Child) -> io::Result<Option<ExitStatus>> {
    let pid = child.id() as i32;
    match crate::process_group::exited(pid) {
        Ok(true) => (),
        Ok(false) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(None),
        Err(e) => return Err(e),
    }
    // SAFETY: this child leads the group and is still unreaped.
    unsafe {
        libc::killpg(pid, libc::SIGKILL);
    }
    let status = child.wait()?;
    let until = Instant::now() + Duration::from_secs(2);
    while !crate::process_group::gone(pid) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(Some(status))
}

pub fn check_wait(deadline: Option<Instant>, interruptible: bool) -> Result<(), Halt> {
    if interruptible && stopping() {
        return Err(Halt::Stopped);
    }
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Err(Halt::TimedOut);
    }
    Ok(())
}

// Polling for readiness alone is not enough: even a writable pipe may
// block on a write larger than the space remaining in the kernel buffer.
pub(crate) fn pipe(fd: &impl AsRawFd, events: i16) -> io::Result<libc::pollfd> {
    let fd = fd.as_raw_fd();
    // SAFETY: the caller owns this pipe end and exclusively manages its blocking mode.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(libc::pollfd { fd, events, revents: 0 })
}

fn retry(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
}

fn read_chunk(fd: &mut libc::pollfd, stream: &mut impl Read, bytes: &mut Vec<u8>) -> io::Result<()> {
    if fd.revents != 0 {
        let mut buf = [0; 32768];
        match stream.read(&mut buf) {
            Ok(0) => fd.fd = -1,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(e) if retry(&e) => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn communicate(
    child: &mut Child,
    mut input: &[u8],
    deadline: Option<Instant>,
    interruptible: bool,
    max: usize,
) -> Result<Output> {
    let mut writer = child.stdin.take().filter(|_| !input.is_empty());
    let mut out = child.stdout.take().context("no stdout")?;
    let mut err = child.stderr.take().context("no stderr")?;
    let mut pipes = [
        pipe(&out, libc::POLLIN)?,
        pipe(&err, libc::POLLIN)?,
        match &writer {
            Some(w) => pipe(w, libc::POLLOUT)?,
            None => libc::pollfd { fd: -1, events: 0, revents: 0 },
        },
    ];
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    loop {
        check_wait(deadline, interruptible)?;
        if let Some(status) = reap_group(child)? {
            drop(writer);
            // Read the pipes themselves after exit. On macOS poll can return
            // no events even though read can already observe data or EOF.
            let until = Instant::now() + Duration::from_millis(500);
            for (stream, buf) in [(&mut out as &mut dyn Read, &mut stdout), (&mut err as &mut dyn Read, &mut stderr)] {
                let mut chunk = [0; 32768];
                loop {
                    check_wait(deadline, interruptible)?;
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(e) if retry(&e) => std::thread::sleep(Duration::from_millis(2)),
                        Err(e) => return Err(e.into()),
                    }
                    anyhow::ensure!(
                        Instant::now() < until,
                        "child exited with an open output pipe outside its process group"
                    );
                }
            }
            anyhow::ensure!(stdout.len().saturating_add(stderr.len()) <= max, "command output exceeds limit");
            return Ok(Output { status, stdout, stderr });
        }
        let timeout = if pipes[0].fd < 0 && pipes[1].fd < 0 { 2 } else { 50 };
        let ms = deadline
            .map_or(timeout, |d| d.saturating_duration_since(Instant::now()).as_millis().min(timeout as u128) as i32);
        // SAFETY: poll borrows the array only during this call. Negative fds are ignored.
        let n = unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as _, ms) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if retry(&e) {
                continue;
            }
            return Err(e.into());
        }
        read_chunk(&mut pipes[0], &mut out, &mut stdout)?;
        read_chunk(&mut pipes[1], &mut err, &mut stderr)?;
        anyhow::ensure!(stdout.len().saturating_add(stderr.len()) <= max, "command output exceeds limit");
        if pipes[2].revents != 0
            && let Some(w) = writer.as_mut()
        {
            match w.write(&input[..input.len().min(32768)]) {
                Ok(0) => anyhow::bail!("child input stalled"),
                Ok(n) => input = &input[n..],
                Err(e) if retry(&e) => continue,
                // A child can legitimately exit without consuming its input.
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => input = &[],
                Err(e) => return Err(e.into()),
            }
            if input.is_empty() {
                writer.take();
                pipes[2].fd = -1;
            }
        }
    }
}

pub fn terminate(child: &mut Child) {
    stop_group(child, libc::SIGTERM);
}

pub fn stop_group(child: &mut Child, first: i32) {
    let pid = child.id() as i32;
    // ECHILD also covers a drain failure after we already reaped the
    // child. Never signal an unowned group in that case.
    for sig in [first, libc::SIGKILL] {
        match reap_group(child) {
            Ok(None) => (),
            _ => return,
        }
        // SAFETY: only this thread reaps the child. A concurrent exit pins
        // the PID until the next successful reap.
        unsafe {
            libc::killpg(pid, sig);
        }
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            if !matches!(reap_group(child), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Feed a child whose stdout and stderr already have live readers. The caller
/// retains the pipe as a liveness signal for the duration of the run.
pub fn feed(child: &mut Child, mut data: &[u8], deadline: Option<Instant>) -> Result<()> {
    let writer = child.stdin.as_mut().context("no child input")?;
    let mut fd = pipe(writer, libc::POLLOUT)?;
    while !data.is_empty() {
        check(deadline)?;
        // SAFETY: one valid pollfd for the duration of this call.
        let n = unsafe { libc::poll(&mut fd, 1, 50) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if retry(&e) {
                continue;
            }
            return Err(e.into());
        }
        if n > 0 {
            match writer.write(&data[..data.len().min(32768)]) {
                Ok(0) => anyhow::bail!("child closed input"),
                Ok(n) => data = &data[n..],
                Err(e) if retry(&e) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

/// Stream directly between two process groups without buffering a whole
/// artifact. Both ends must succeed, and either one can stall or exit early.
pub fn pipeline(source: &mut Command, sink: &mut Command, deadline: Option<Instant>) -> Result<()> {
    pipeline_from(source, Stdio::null(), sink, deadline)
}

pub fn pipeline_from(source: &mut Command, input: Stdio, sink: &mut Command, deadline: Option<Instant>) -> Result<()> {
    check(deadline)?;
    let mut src = source.process_group(0).stdin(input).stdout(Stdio::piped()).spawn()?;
    let pipe = src.stdout.take().context("no pipeline output")?;
    let dst = match sink.process_group(0).stdin(Stdio::from(pipe)).spawn() {
        Ok(child) => child,
        Err(e) => {
            terminate(&mut src);
            return Err(e.into());
        }
    };
    // Command retains the read end after spawn unless replaced.
    sink.stdin(Stdio::null());
    let mut children = [Some(src), Some(dst)];
    let result = (|| -> Result<()> {
        while children.iter().any(Option::is_some) {
            check(deadline)?;
            for slot in &mut children {
                if let Some(child) = slot
                    && let Some(status) = reap_group(child)?
                {
                    *slot = None;
                    anyhow::ensure!(status.success(), "pipeline child exited with {status}");
                }
            }
            if children.iter().any(Option::is_some) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Ok(())
    })();
    for mut child in children.into_iter().flatten() {
        terminate(&mut child);
    }
    result
}

/// Run a command to the end, capturing its output, in a group of its own.
pub fn output(
    cmd: &mut Command,
    input: Option<&[u8]>,
    deadline: Option<Instant>,
    interruptible: bool,
) -> Result<Output> {
    output_limited(cmd, input, deadline, interruptible, usize::MAX)
}

pub fn output_limited(
    cmd: &mut Command,
    input: Option<&[u8]>,
    deadline: Option<Instant>,
    interruptible: bool,
    max: usize,
) -> Result<Output> {
    cmd.process_group(0).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    let program = cmd.get_program().to_string_lossy().into_owned();
    check_wait(deadline, interruptible)?;
    let mut child = cmd.spawn().with_context(|| format!("can't run {program}"))?;
    let result = communicate(&mut child, input.unwrap_or_default(), deadline, interruptible, max);
    if result.is_err() {
        terminate(&mut child);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_pipeline_stops_both_children() {
        for stalled_source in [true, false] {
            let mut src = Command::new("sh");
            src.arg("-c").arg(if stalled_source { "exec sleep 30" } else { "exec yes" });
            let mut sink = Command::new("sh");
            sink.arg("-c").arg(if stalled_source { "exec cat >/dev/null" } else { "exec sleep 30" });
            let start = Instant::now();
            let error = pipeline(&mut src, &mut sink, Some(start + Duration::from_millis(250))).unwrap_err();
            assert_eq!(halt_of(&error), Some(Halt::TimedOut));
            assert!(start.elapsed() < Duration::from_secs(5));
        }
    }

    #[test]
    fn full_pipes_in_both_directions_make_progress() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("head -c 1048576 /dev/zero; head -c 1048576 /dev/zero >&2; cat");
        let input = vec![42; 1 << 20];
        let out = output(&mut cmd, Some(&input), Some(Instant::now() + Duration::from_secs(5)), true).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stderr.len(), input.len());
        assert_eq!(out.stdout.len(), 2 * input.len());
        assert_eq!(&out.stdout[input.len()..], input);
    }

    #[test]
    fn a_blocked_writer_observes_the_deadline() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let start = Instant::now();
        let err =
            output(&mut cmd, Some(&vec![0; 1 << 20]), Some(start + Duration::from_millis(200)), true).unwrap_err();
        assert_eq!(halt_of(&err), Some(Halt::TimedOut));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn inherited_pipes_do_not_outlive_the_group_leader() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 30 & printf done; exit 7");
        let out = output(&mut cmd, None, Some(Instant::now() + Duration::from_secs(5)), true).unwrap();
        assert_eq!(out.stdout, b"done");
        assert_eq!(out.status.code(), Some(7));
    }

    #[test]
    fn a_deadline_ends_the_whole_group() {
        let mut cmd = Command::new("bash");
        // The background sleep ignores TERM, so only KILL ends it.
        cmd.arg("-c").arg("trap '' TERM; sleep 30 & echo $! ; wait");
        let started = Instant::now();
        let err = output(&mut cmd, None, Some(Instant::now() + Duration::from_millis(300)), false).unwrap_err();
        assert_eq!(halt_of(&err), Some(Halt::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn output_and_input_pass_through() {
        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg("cat; echo err >&2; exit 3");
        let out = output(&mut cmd, Some(b"hi\n"), None, true).unwrap();
        assert_eq!(
            (out.status.code(), out.stdout.as_slice(), out.stderr.as_slice()),
            (Some(3), &b"hi\n"[..], &b"err\n"[..])
        );
    }
}
