//! Runs in place, in the caller's directory, under one of the machine's slots.

use std::{
    ffi::{OsStr, OsString},
    io::{self, IsTerminal, Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};

use super::{Job, Outcome, Waited, exit_code, fetch_with, join_all, local_script, wait_child};
use crate::{
    output::{Stream, tee},
    proc,
    signals::Signals,
    state::{
        RunState, State,
        local::{self, Process},
    },
};

/// Sources the run's environment, runs the target's setup in the tree (which
/// may hand variables on through $XT_ENV), then becomes the command.
const WRAPPER: &str = r#"IFS= read -r xt_start && [ "$xt_start" = go ] || exit 125
unset xt_start
exec </dev/null
set -a; . "$1"; set +a; rm -f "$1"
if [ -n "$3" ]; then
    export XT_ENV="$4"
    (umask 077 && : >"$XT_ENV")
    (cd "$5" && bash -c "$3") || {
        rc=$?
        rm -f "$XT_ENV"
        echo "xt: setup failed with exit $rc" >&2
        exit 125
    }
    set -a; . "$XT_ENV"; set +a
    rm -f "$XT_ENV"
    unset XT_ENV
fi
exec bash -c "$2""#;

/// A dedicated child of xt. Its stdin is a private control pipe. EOF means xt
/// died, even if nobody ever requests this slot again.
pub fn supervise(state: &State, id: &str, tree: &Path, setup: &str, sig: &Signals) -> Result<i32> {
    supervise_with(state, id, sig, |dir, line| launch(dir, line, setup, tree))
}

type Started = (std::process::Child, Option<crate::cgroup::Group>);

fn supervise_with(
    state: &State,
    id: &str,
    sig: &Signals,
    launch: impl FnOnce(&Path, &str) -> Result<Started>,
) -> Result<i32> {
    ensure!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "invalid run id");
    let dir = state.run_dir(id);
    let _guard = state.lock(&format!("runs/{id}/local.lock"))?;
    let m = state.read_meta(id)?;
    // SAFETY: getppid takes no arguments and has no preconditions.
    let parent = unsafe { libc::getppid() };
    ensure!(m.pid == parent as u32 && state.owner_alive(id) && m.state == RunState::Running, "run {id} lost its owner");
    ensure!(local::load(&dir)? == Process::Intended, "run {id} is not awaiting launch");
    ensure!(!m.expires_us.is_some_and(|end| crate::time::now_us() >= end), "lease expired before launch");
    let holder = crate::lease::Monitor::new(state, m.lease.as_deref())?;
    let (mut child, group) = launch(&dir, &m.command)?;
    let outcome = watch(&mut child, sig, crate::relief::Monitor::new(state, &m), m.expires_us, holder);
    let mut usage = crate::process_group::receipt(id, &m.workspace, outcome.as_ref().copied().unwrap_or(125))?;
    if let Some(group) = group {
        group.finish(&mut usage)?;
    }
    let code = outcome?;
    if !m.toolchains.is_empty() {
        usage["toolchains"] = serde_json::to_value(&m.toolchains)?;
    }
    let result = crate::state::write_atomic(&dir.join("usage.json"), usage.to_string().as_bytes());
    if let Err(e) = result {
        eprintln!("xt: couldn't save run measurements: {e}");
    }
    Ok(code)
}

fn launch(dir: &Path, line: &str, setup: &str, tree: &Path) -> Result<Started> {
    let tty = io::stdout().is_terminal();
    let mut cmd = Command::new("bash");
    if tty {
        // SAFETY: only async-signal-safe syscalls before exec. stdout is
        // the slave. Keep stdin as the startup gate until activation.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(1, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    } else {
        cmd.process_group(0);
    }
    let child = cmd
        .arg("-c")
        .arg(if tty { WRAPPER.replace("exec </dev/null", "exec <&1") } else { WRAPPER.into() })
        .arg("xt")
        .arg(dir.join("env"))
        .arg(line)
        .arg(setup)
        .arg(dir.join("setup-env"))
        .arg(tree)
        .stdin(Stdio::piped())
        .spawn()
        .context("can't start bash")?;
    activate(dir, child)
}

fn activate(dir: &Path, mut child: std::process::Child) -> Result<Started> {
    let pgid = child.id();
    let mut gate = child.stdin.take().context("missing startup pipe")?;
    let mut group = None;
    let start = local::activate(dir, pgid).and_then(|_| {
        group = crate::cgroup::Group::attach(pgid, &dir.join("cgroup"))?;
        Ok(gate.write_all(b"go\n")?)
    });
    drop(gate);
    if let Err(e) = start {
        // EOF before 'go' exits the wrapper without setup or user code.
        let _ = child.wait();
        return Err(e);
    }
    Ok((child, group))
}

/// An intercepted command inherits the original streams. Carry stdin on a
/// separate descriptor until both generations have finished using fd 0 for
/// their private control pipes. No shell sees the arguments or the input.
pub fn run_shim(
    state: &State,
    id: &str,
    argv: &[OsString],
    path: &OsStr,
    parallelism: Option<&str>,
    sig: &Signals,
    publisher: Option<&crate::merge::Publisher>,
) -> Result<Option<i32>> {
    if sig.stop().is_some() {
        return Ok(None);
    }
    // SAFETY: F_DUPFD returns a fresh owned descriptor. This single-threaded
    // shim spawns only the supervisor while that descriptor is inheritable.
    let input = unsafe { libc::fcntl(0, libc::F_DUPFD, 3) };
    if input < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let input = unsafe { OwnedFd::from_raw_fd(input) };
    let mut supervisor = Command::new(crate::gate::executable()?);
    crate::identity::agent::filter_env(state, &mut supervisor)?;
    if let Some(key) = parallelism {
        supervisor.env(key, "1");
    }
    if publisher.is_some() {
        supervisor.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = supervisor
        .arg("__supervise-shim")
        .arg(id)
        .arg(input.as_raw_fd().to_string())
        .arg("--")
        .args(argv)
        .env("PATH", path)
        .stdin(Stdio::piped())
        .spawn()
        .context("can't start shim supervisor")?;
    drop(input);
    let mut control = child.stdin.take().context("missing shim control pipe")?;
    let pipes = if let Some(p) = publisher {
        vec![
            p.tee(child.stdout.take().context("missing shared stdout")?, false),
            p.tee(child.stderr.take().context("missing shared stderr")?, true),
        ]
    } else {
        Vec::new()
    };
    let result = match wait_child(&mut child, sig, None)? {
        Waited::Exited(status) => {
            ensure!(
                matches!(local::load(&state.run_dir(id))?, Process::Active { .. }),
                "supervisor did not launch run {id}"
            );
            ensure!(status.code().is_some(), "lost shim supervisor for run {id}");
            Ok(Some(exit_code(status)))
        }
        Waited::Stop(s) => {
            let _ = control.write_all(&[s as u8]);
            drop(control);
            ensure!(super::wait_for(&mut child, Duration::from_secs(8))?.is_some(), "shim cleanup pending");
            Ok(None)
        }
        Waited::Deadline => unreachable!(),
    };
    ensure!(super::join_all(pipes), "shared output did not finish");
    result
}

/// Hand a foreground terminal to the gated process group before releasing
/// the startup pipe. Never steal a terminal from another foreground job.
struct Foreground {
    fd: i32,
    previous: i32,
    child: i32,
}

impl Drop for Foreground {
    fn drop(&mut self) {
        // SAFETY: this supervisor still holds the inherited terminal. Ignore
        // SIGTTOU only for the duration of the handback from the background.
        unsafe {
            if libc::tcgetpgrp(self.fd) == self.child {
                let old = libc::signal(libc::SIGTTOU, libc::SIG_IGN);
                libc::tcsetpgrp(self.fd, self.previous);
                libc::signal(libc::SIGTTOU, old);
            }
        }
    }
}

pub fn supervise_shim(state: &State, id: &str, input: i32, argv: &[OsString], sig: &Signals) -> Result<i32> {
    ensure!(input >= 3, "invalid input descriptor");
    let mut foreground = None;
    supervise_with(state, id, sig, |dir, _| {
        let mut child = Command::new(std::env::current_exe()?)
            .arg("__start-shim")
            .arg(input.to_string())
            .arg("--")
            .args(argv)
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()
            .context("can't start shim worker")?;
        let pid = child.id() as i32;
        // SAFETY: the child leads its own group and is blocked on the startup pipe.
        unsafe {
            let previous = libc::getpgrp();
            if libc::tcgetpgrp(input) == previous {
                if libc::tcsetpgrp(input, pid) != 0 {
                    let err = io::Error::last_os_error();
                    drop(child.stdin.take());
                    let _ = child.wait();
                    return Err(err.into());
                }
                foreground = Some(Foreground { fd: input, previous, child: pid });
            }
        }
        activate(dir, child)
    })
}

pub fn start_shim(input: i32, argv: &[OsString]) -> Result<i32> {
    let mut start = [0; 3];
    io::stdin().read_exact(&mut start)?;
    ensure!(input >= 3 && &start == b"go\n", "invalid shim launch");
    // SAFETY: replace the consumed control pipe with the original stdin,
    // then close the extra descriptor before the tool sees it.
    unsafe {
        if libc::dup2(input, 0) < 0 {
            return Err(io::Error::last_os_error().into());
        }
        libc::close(input);
    }
    Err(Command::new(&argv[0]).args(&argv[1..]).exec()).context("can't execute gated tool")
}

pub(super) fn watch(
    child: &mut std::process::Child,
    sig: &Signals,
    mut monitor: Option<crate::relief::Monitor<'_>>,
    expires_us: Option<u64>,
    holder: Option<crate::lease::Monitor<'_>>,
) -> Result<i32> {
    let mut control = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    loop {
        if let Some(status) = proc::reap_group(child)? {
            return Ok(exit_code(status));
        }
        let expired = expires_us.is_some_and(|end| crate::time::now_us() >= end);
        if expired || holder.as_ref().is_some_and(|h| h.lost()) {
            if let Some(monitor) = &mut monitor {
                monitor.resume(child);
            }
            proc::stop_group(child, libc::SIGTERM);
            return Ok(if expired { crate::run::TIMED_OUT } else { crate::run::CANCELLED });
        }
        if let Some(monitor) = &mut monitor {
            monitor.poll(child);
        }
        // SAFETY: one valid pollfd. EOF, a stop byte or a broken control pipe
        // all request shutdown. The command never inherits this pipe.
        let ready = unsafe { libc::poll(&mut control, 1, 50) };
        if ready == 0 && sig.stop().is_none() {
            continue;
        }
        if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted && sig.stop().is_none() {
            continue;
        }
        let mut byte = [0];
        if ready > 0 && control.revents & libc::POLLIN != 0 {
            let _ = io::stdin().read_exact(&mut byte);
        }
        let first = if byte[0] == libc::SIGINT as u8 { libc::SIGINT } else { libc::SIGTERM };
        if let Some(monitor) = &mut monitor {
            monitor.resume(child);
        }
        proc::stop_group(child, first);
        return Ok(crate::run::CANCELLED);
    }
}

pub fn run(job: &Job, sig: &Signals) -> Result<Outcome> {
    crate::proc::check(job.deadline)?;
    let dir = job.state.run_dir(job.id);
    let tools = crate::software::managed::prepare(&job.state.root, &dir, job.toolchains, job.deadline, || {
        sig.stop().is_some()
    })?;
    let env_file = dir.join("env");
    {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&env_file)?;
        f.write_all(job.env.script().as_bytes())?;
        f.write_all(tools.as_bytes())?;
    }
    let tree = job.repo.map(|r| r.root.as_path()).unwrap_or(job.cwd);
    let mut supervisor = Command::new(std::env::current_exe()?);
    crate::identity::agent::filter_env(job.state, &mut supervisor)?;
    supervisor
        .arg("__supervise-local")
        .arg(job.id)
        .arg(tree)
        .arg(job.target.setup.as_deref().unwrap_or(""))
        .current_dir(job.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let terminal =
        if job.tty { Some(crate::terminal::open(&mut supervisor, job.state, job.id, job.session)?) } else { None };
    let mut child = supervisor.spawn().context("can't start the local supervisor")?;
    let mut control = child.stdin.take().context("missing supervisor control pipe")?;
    drop(supervisor);
    let handles = if let Some(t) = &terminal {
        vec![tee(t.master.try_clone()?, Stream::Out, job.log.clone())]
    } else {
        vec![
            tee(child.stdout.take().context("no stdout")?, Stream::Out, job.log.clone()),
            tee(child.stderr.take().context("no stderr")?, Stream::Err, job.log.clone()),
        ]
    };
    let outcome = match wait_child(&mut child, sig, job.deadline)? {
        Waited::Exited(status) => Outcome::Exited(exit_code(status)),
        Waited::Stop(s) => {
            let _ = control.write_all(&[s as u8]);
            drop(control);
            ensure!(super::wait_for(&mut child, Duration::from_secs(8))?.is_some(), "supervisor cleanup pending");
            Outcome::Cancelled
        }
        Waited::Deadline => {
            drop(control);
            ensure!(super::wait_for(&mut child, Duration::from_secs(8))?.is_some(), "supervisor cleanup pending");
            Outcome::TimedOut
        }
    };
    join_all(handles);
    ensure!(matches!(local::load(&dir)?, Process::Active { .. }), "supervisor did not launch run {}", job.id);
    if let Outcome::Exited(code) = outcome
        && job.results.enabled()
        && let Err(e) = crate::results::local(job, code)
    {
        crate::results::transport_error(job, code, e);
    }
    if !job.fetch.is_empty() && !matches!(outcome, Outcome::Cancelled) {
        let mut cmd = Command::new("bash");
        cmd.arg(local_script(job.state)?).arg("fetch").arg(job.cwd).args(job.fetch);
        if let Err(e) = fetch_with(cmd, &job.fetch_dir(), job.deadline) {
            eprintln!("xt: {e:#}");
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn failed_activation_never_releases_the_startup_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::at(dir.path().into()).unwrap();
        let (id, _owner) = state.reserve_run().unwrap();
        local::intend(&state, &id).unwrap();
        let run = state.run_dir(&id);
        fs::create_dir(run.join(format!("remote.tmp{}", std::process::id()))).unwrap();
        let marker = run.join("marker");
        let line = format!("touch '{}'", marker.display());
        let err = launch(&run, &line, &line, dir.path()).unwrap_err();
        assert!(err.to_string().contains("can't record the local process"));
        assert_eq!(local::load(&run).unwrap(), Process::Intended);
        assert!(!marker.exists());
    }
}
