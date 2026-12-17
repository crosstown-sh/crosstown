//! An owned native worker (direct or SSH) or a machine reached over SSH. Each slot has one checkout that every caller
//! shares; a run moves it to the snapshot with `git checkout`, so files that
//! didn't change keep their times and the build there stays warm.

mod helpers;
mod ports;
pub(crate) use helpers::{Survey, WORKER_PLATFORMS, discover_platform, doctor, survey};

use std::{
    ffi::OsString,
    io::Read,
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};

use super::{Job, Outcome, RUN_SCRIPT, Waited, exit_code, fetch_with, join_all, script_sum, wait_child, wait_for};
use crate::{
    command::quote_all,
    config::{Target, expand_home},
    output::{Stream, tee},
    proc,
    signals::Signals,
    state::{
        State,
        ssh::{Execution, Phase},
    },
};

// Only an owned SSH host uses the target's shell environment for discovery.
// Never forward the job environment, source a profile or run setup during a probe.
pub(crate) fn inventory_path(t: &Target) -> Option<&str> {
    if t.kind != crate::config::Kind::Ssh || t.worker_guest() {
        return None;
    }
    t.env.get("PATH").map(String::as_str)
}

// The two fields describe a host only for native SSH work. Guests can
// legitimately have a different OS or architecture from their host.
pub(crate) fn declared_host(t: &Target) -> Option<(&str, &str)> {
    if t.kind != crate::config::Kind::Ssh || t.worker_guest() {
        return None;
    }
    Some((t.os.as_deref()?, crate::config::worker_arch(t.arch.as_deref()?)))
}

fn verify_host(t: &Target, os: &str, arch: &str) -> Result<()> {
    if declared_host(t).is_some_and(|expected| expected != (os, arch)) {
        return Err(anyhow::Error::new(crate::connector::CheckIssue::WorkerPlatformMismatch)
            .context(crate::worker_queue::Refused("SSH platform mismatch")));
    }
    Ok(())
}

fn inventory_script(path: &str) -> Result<String> {
    // Build a single assignment. Only the remote login HOME and PATH may
    // expand. Quote every literal independently, including embedded quotes.
    let mut dirs = Vec::new();
    for part in path.split(':') {
        let (prefix, rest) = if let Some(tail) = part.strip_prefix("$HOME/").or_else(|| part.strip_prefix("${HOME}/")) {
            (r#""$HOME"/"#, tail)
        } else if matches!(part, "$PATH" | "${PATH}") {
            (r#""$PATH""#, "")
        } else {
            anyhow::ensure!(part.starts_with('/'), "SSH inventory PATH needs absolute directories, $HOME/ or $PATH");
            ("", part)
        };
        anyhow::ensure!(
            !rest.contains(['$', '{', '}', '\n', '\r', '\0']),
            "SSH inventory PATH cannot depend on job variables or shell expressions"
        );
        dirs.push(format!("{prefix}{}", crate::command::quote(rest)));
    }
    Ok(format!("export PATH={}\nexec \"$@\"", dirs.join(":")))
}

#[derive(Debug)]
pub(crate) struct Unreachable;

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("worker unreachable")
    }
}
impl std::error::Error for Unreachable {}

// OpenSSH also returns 255 on host-key or authentication failures. Only
// a connection failure is a reason to send an opted-in wake packet.
fn check_connection(target: &Target, out: &Output) -> Result<()> {
    if target.wake.is_some() && out.status.code() == Some(255) {
        let error = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        if target.kind == crate::config::Kind::Xtd
            || [
                "connection timed out",
                "operation timed out",
                "connection refused",
                "no route to host",
                "host is down",
                "network is unreachable",
            ]
            .iter()
            .any(|message| error.contains(message))
        {
            return Err(Unreachable.into());
        }
        return Err(anyhow::anyhow!("SSH transport refused")
            .context(crate::worker_queue::Refused("worker connection failed, check SSH credentials and host key")));
    }
    Ok(())
}

#[derive(Debug)]
pub struct NoHelper;

impl std::fmt::Display for NoHelper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this operation requires a native xtd build for this host, set xtd_path")
    }
}

impl std::error::Error for NoHelper {}

#[derive(Clone)]
enum Transport {
    Direct(Box<crate::identity::peer::direct::Endpoint>),
    Ssh(Box<Ssh>),
}

#[derive(Clone)]
struct Ssh {
    platform: Option<(String, String)>,
    program: Vec<String>,
    options: Vec<String>,
    port: Option<u16>,
    // All copies of a worker, including its watchdog, share the trust file.
    pins: Option<std::sync::Arc<tempfile::NamedTempFile>>,
    // And the lease's own login key, when the provider registered one.
    login: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

#[derive(Clone)]
pub struct Remote {
    transport: Transport,
    path: Option<OsString>,
    host: String,
    pub work_dir: String,
    helper: Option<String>,
    native: bool,
    adapter_env: Vec<String>,
}

/// The longest directory ssh's shared connections can live in: a socket's path is at
/// most 104 bytes on macOS (108 on Linux), less its nul, the 40 of `%C` and its slash,
/// and the 17 ssh adds while it makes one.
const CONTROL_DIR_MAX: usize = 104 - 1 - 41 - 17;

/// Where ssh keeps its shared connections: the state dir's `ssh`, or, when that is too
/// deep for a socket's path, a private dir under /tmp. None if neither will do: then
/// every ssh connects on its own, which works but is slower.
pub fn control_dir(root: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let own = root.join("ssh");
    if own.as_os_str().len() <= CONTROL_DIR_MAX {
        return Some(own);
    }
    let uid = unsafe { libc::getuid() };
    let dir = std::path::PathBuf::from(format!("/tmp/xt-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    // Ours alone: a dir, not a link, that we own and nobody else may enter.
    let m = std::fs::symlink_metadata(&dir).ok()?;
    (m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0).then_some(dir)
}

/// One OpenSSH public key, `TYPE BASE64` and nothing else, in canonical form.
/// Returns its SHA-256 fingerprint for review.
pub(crate) fn host_key_fingerprint(raw: &str) -> Result<String> {
    use russh::keys::ssh_key::{Algorithm, HashAlg, PublicKey};
    anyhow::ensure!(
        raw.len() <= 16384 && raw.split(' ').count() == 2 && raw.bytes().all(|b| b.is_ascii_graphic() || b == b' '),
        "expected only SSH key type and base64 data"
    );
    let parsed = PublicKey::from_openssh(raw).map_err(|_| anyhow::anyhow!("invalid SSH public key"))?;
    anyhow::ensure!(parsed.to_openssh().ok().as_deref() == Some(raw), "noncanonical SSH host key");
    anyhow::ensure!(
        matches!(parsed.algorithm(), Algorithm::Ed25519 | Algorithm::Ecdsa { .. } | Algorithm::Rsa { .. }),
        "unsupported SSH host key type"
    );
    Ok(parsed.fingerprint(HashAlg::Sha256).to_string())
}

/// The name a pinned key file uses for a destination: its host, without a user.
pub(crate) fn pin_alias(host: &str) -> &str {
    let address = host.rsplit_once('@').map_or(host, |(_, h)| h);
    if crate::config::valid_name(address) && !address.starts_with(['-', '.']) { address } else { "pinned" }
}

/// A private known-hosts file holding exactly these keys for `alias`.
pub(crate) fn pin_file(alias: &str, keys: &[String]) -> Result<tempfile::NamedTempFile> {
    use std::io::Write;
    // The path is parsed a second time by OpenSSH. Keep expansion
    // tokens, whitespace and user-configured directories out of it.
    let mut file = tempfile::Builder::new().prefix("xt-pins-").tempfile_in("/tmp")?;
    for key in keys {
        writeln!(file, "{alias} {key}")?;
    }
    file.flush()?;
    Ok(file)
}

/// The OpenSSH options that check a host against `pin_file` alone.
pub(crate) fn pin_options(alias: &str, file: &std::path::Path) -> [String; 6] {
    [
        format!("HostKeyAlias={alias}"),
        format!("UserKnownHostsFile={}", file.display()),
        "GlobalKnownHostsFile=/dev/null".into(),
        "UpdateHostKeys=no".into(),
        "VerifyHostKeyDNS=no".into(),
        "CheckHostIP=no".into(),
    ]
}

/// A target's own host keys: between 1 and 16 distinct, valid public keys.
pub(crate) fn check_pins(t: &Target) -> Result<()> {
    anyhow::ensure!(t.host_keys.len() <= 16, "list at most 16 keys");
    let mut seen = std::collections::BTreeSet::new();
    for key in &t.host_keys {
        host_key_fingerprint(key)?;
        anyhow::ensure!(seen.insert(key), "duplicate SSH host key");
    }
    Ok(())
}

impl Remote {
    pub fn new(target: &Target, state: &State) -> Result<Remote> {
        if target.kind == crate::config::Kind::Xtd {
            return Ok(Self {
                transport: Transport::Direct(Box::new(crate::identity::peer::direct::Endpoint::new(target, state)?)),
                path: None,
                host: target.host.clone().context("missing peer address")?,
                work_dir: target.work_dir.clone().context("missing peer directory")?,
                helper: None,
                native: true,
                adapter_env: vec![],
            });
        }
        let mut program = target.ssh.clone().unwrap_or_else(|| vec!["ssh".into()]);
        if program.is_empty() {
            program.push("ssh".into());
        }
        let mut options: Vec<String> = [
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=15",
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ServerAliveCountMax=4",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // A short-lived machine can reuse a previous machine's address.
        match if target.connector().metered_machine() { None } else { control_dir(&state.root) } {
            Some(dir) => options.extend([
                "-o".into(),
                "ControlMaster=auto".into(),
                "-o".into(),
                format!("ControlPath={}/%C", dir.display()),
                "-o".into(),
                "ControlPersist=10m".into(),
            ]),
            None => options.extend(["-o".into(), "ControlMaster=no".into()]),
        }
        if target.connector().metered_machine() {
            for value in ["StrictHostKeyChecking=yes", "ControlPath=none", "ForwardAgent=no", "ClearAllForwardings=yes"]
            {
                options.extend(["-o".to_string(), value.to_string()]);
            }
        }
        if let Some(identity) = &target.identity {
            options.push("-i".into());
            options.push(expand_home(identity).display().to_string());
        }
        let host = target.host.clone().context("an ssh target needs a host")?;
        // Keys from the member's tailnet replace trust on first use. OpenSSH
        // keeps the first value it reads, so these come before ssh_options.
        // The member's own SSH config still chooses the user, key and route.
        let mut pins = None;
        if target.kind == crate::config::Kind::Ssh && !target.host_keys.is_empty() {
            let alias = pin_alias(&host);
            let file = pin_file(alias, &target.host_keys)?;
            options.extend(["-o".into(), "StrictHostKeyChecking=yes".into()]);
            for option in pin_options(alias, file.path()) {
                options.extend(["-o".into(), option]);
            }
            pins = Some(std::sync::Arc::new(file));
        }
        options.extend(target.ssh_options.iter().cloned());
        Ok(Remote {
            transport: Transport::Ssh(Box::new(Ssh {
                program,
                options,
                port: target.port,
                pins,
                login: None,
                platform: None,
            })),
            helper: Some(script_sum()),
            native: false,
            adapter_env: target.machine.as_ref().map(|spec| spec.env.clone()).unwrap_or_default(),
            path: None,
            host,
            work_dir: target.work_dir.clone().context("an ssh target needs a work_dir")?,
        })
    }

    pub(crate) fn pin_endpoint(&mut self, alias: &str, keys: &[String]) -> Result<()> {
        let Transport::Ssh(ssh) = &mut self.transport else { bail!("expected SSH transport") };
        let file = pin_file(alias, keys)?;
        ssh.options.extend(["-F".into(), "/dev/null".into()]);
        for option in pin_options(alias, file.path()) {
            ssh.options.extend(["-o".into(), option]);
        }
        ssh.pins = Some(std::sync::Arc::new(file));
        Ok(())
    }

    /// Log in with only this lease's key. `keep` holds the key file until the
    /// last copy of this worker, its Git transport included, is gone.
    pub(crate) fn use_identity(
        &mut self,
        path: &std::path::Path,
        keep: std::sync::Arc<dyn std::any::Any + Send + Sync>,
    ) -> Result<()> {
        let Transport::Ssh(ssh) = &mut self.transport else { bail!("expected SSH transport") };
        let path = path.to_str().filter(|p| !p.contains(char::is_whitespace)).context("invalid SSH key path")?;
        ssh.options.extend(["-o".into(), "IdentitiesOnly=yes".into(), "-i".into(), path.to_owned()]);
        ssh.login = Some(keep);
        Ok(())
    }

    // SSH wrappers and Git's transport are distinct from the local adapter.
    // Strip credentials even if ssh_config has a matching SendEnv rule.
    fn strip_adapter_env(&self, cmd: &mut Command) {
        for key in &self.adapter_env {
            cmd.env_remove(key);
        }
    }

    fn direct(&self) -> bool {
        matches!(self.transport, Transport::Direct(_))
    }

    fn ssh(&self) -> Result<&Ssh> {
        match &self.transport {
            Transport::Ssh(ssh) => Ok(ssh),
            Transport::Direct(_) => bail!("direct workers do not support SSH commands"),
        }
    }

    pub fn command(&self, words: &[&str]) -> Result<Command> {
        Ok(self.ssh_command(self.ssh()?, words))
    }

    fn ssh_command(&self, ssh: &Ssh, words: &[&str]) -> Command {
        let mut cmd = Command::new(&ssh.program[0]);
        cmd.args(&ssh.program[1..]).args(&ssh.options);
        if let Some(p) = ssh.port {
            cmd.arg("-p").arg(p.to_string());
        }
        if let Some(path) = &self.path {
            cmd.env("PATH", path);
        }
        self.strip_adapter_env(&mut cmd);
        cmd.arg(&self.host).arg(quote_all(words));
        cmd
    }

    /// Run words on the host and capture the answer. `deadline` and a stop end
    /// it, except for cleanup (`interruptible` false), which must get through.
    pub fn capture(
        &self,
        words: &[&str],
        input: Option<&[u8]>,
        deadline: Option<Instant>,
        interruptible: bool,
    ) -> Result<Output> {
        proc::output(&mut self.command(words)?, input, deadline, interruptible)
    }

    /// Cleanup may outlive the job deadline, but has its own limit.
    fn cleanup_capture(&self, words: &[&str]) -> Result<Output> {
        proc::output(&mut self.helper_command(words), None, Some(Instant::now() + Duration::from_secs(20)), false)
    }

    // The worker advertises only the last successful checkout. Never put
    // untrusted revision syntax into pack-objects or fetch a missing commit.
    fn pack_snapshot(
        &self,
        root: &std::path::Path,
        ws: &str,
        run: &str,
        commit: &str,
        deadline: Option<Instant>,
    ) -> Result<()> {
        use std::io::{Seek, Write};
        let git = || {
            let mut cmd = Command::new("git");
            if let Some(path) = &self.path {
                cmd.env("PATH", path);
            }
            cmd.arg("-C").arg(root).env("GIT_NO_REPLACE_OBJECTS", "1").env("GIT_NO_LAZY_FETCH", "1");
            cmd
        };
        let mut base = self.helper_command(&["base", &self.work_dir, ws]);
        let advertised = proc::output_limited(&mut base, None, deadline, true, 4096)?;
        anyhow::ensure!(advertised.status.success(), "cannot read worker snapshot base");
        let tip = std::str::from_utf8(&advertised.stdout)?.trim();
        let mut revision = tempfile::tempfile()?;
        writeln!(revision, "{commit}")?;
        if !tip.is_empty() {
            anyhow::ensure!(
                tip.len() == commit.len() && tip.bytes().all(|c| c.is_ascii_hexdigit()),
                "invalid worker snapshot base"
            );
            let local = proc::output_limited(git().args(["cat-file", "-t", tip]), None, deadline, true, 4096)?;
            if local.status.success() && local.stdout == b"commit\n" {
                // Snapshot commits have no parents. Excluding only the
                // commit doesn't walk its tree on a disjoint history.
                writeln!(revision, "^{tip}\n^{tip}^{{tree}}")?;
            }
        }
        revision.rewind()?;
        let mut pack = git();
        pack.args(["pack-objects", "--quiet", "--stdout", "--revs"]);
        let mut receive = self.helper_command(&["pack", &self.work_dir, ws, run, commit]);
        proc::pipeline_from(&mut pack, revision.into(), &mut receive, deadline).context("sending worker snapshot")
    }

    /// What git runs to reach the host (the port goes in the URL).
    fn git_ssh_command(&self) -> Result<String> {
        let ssh = self.ssh()?;
        let words: Vec<&str> = ssh.program.iter().chain(&ssh.options).map(String::as_str).collect();
        Ok(quote_all(&words))
    }

    fn git_url(&self, path: &str) -> Result<String> {
        Ok(match self.ssh()?.port {
            Some(p) => format!("ssh://{}:{p}{path}", self.host),
            None => format!("ssh://{}{path}", self.host),
        })
    }

    fn script(&self) -> String {
        match &self.helper {
            Some(hash) if self.native => format!("{}/helpers/{hash}.xtd", self.work_dir),
            Some(hash) => format!("{}/helpers/{hash}.sh", self.work_dir),
            None => format!("{}/xt-run.sh", self.work_dir), // pre-versioning runs only
        }
    }

    pub(crate) fn helper_command(&self, args: &[&str]) -> Command {
        let ssh = match &self.transport {
            Transport::Direct(endpoint) => return endpoint.command(self.helper.as_deref(), args),
            Transport::Ssh(ssh) => ssh,
        };
        let script = self.script();
        let mut words = if self.native { vec![script.as_str(), "1"] } else { vec!["bash", script.as_str()] };
        words.extend_from_slice(args);
        self.ssh_command(ssh, &words)
    }

    fn platform(bytes: &[u8]) -> Result<(String, &str)> {
        let platform = std::str::from_utf8(bytes).context("invalid SSH platform")?;
        let (os, arch) = platform.trim().split_once(' ').context("invalid SSH platform")?;
        anyhow::ensure!(crate::config::valid_name(os) && crate::config::valid_name(arch), "invalid SSH platform");
        let os = if os == "Darwin" { "macos".into() } else { os.to_ascii_lowercase() };
        let arch = crate::config::worker_arch(arch);
        Ok((os, arch))
    }

    /// Check a new provider endpoint before sending helper bytes or a tree.
    /// SSH exit 255 can mean a booting server. Other failures are terminal.
    pub(crate) fn check_platform(&mut self, target: &Target, deadline: Option<Instant>) -> Result<bool> {
        let mut probe = self.command(&["uname", "-sm"])?;
        let pinned = self.ssh()?.pins.is_some();
        if pinned {
            probe.env("LC_ALL", "C");
        }
        let out = proc::output_limited(&mut probe, None, deadline, true, 4096)?;
        if out.status.code() == Some(255) {
            if pinned && String::from_utf8_lossy(&out.stderr).contains("Host key verification failed") {
                bail!("provider SSH host key verification failed");
            }
            return Ok(false);
        }
        anyhow::ensure!(out.status.success(), "provider SSH platform probe failed");
        let (os, arch) = Self::platform(&out.stdout)?;
        anyhow::ensure!(target.os.as_ref().is_none_or(|v| *v == os), "provider OS differs from offer");
        anyhow::ensure!(target.arch.as_ref().is_none_or(|v| v == arch), "provider architecture differs from offer");
        self.remember_platform(os, arch)?;
        Ok(true)
    }

    pub(crate) fn check_helper(&self, target: &Target, uname: &str) -> Result<String> {
        let (os, arch) = Self::platform(uname.as_bytes())?;
        let info = helpers::audit(target, &os, arch).context("SSH answers but could not verify local helper")?;
        Ok(info.to_string())
    }

    fn remember_platform(&mut self, os: String, arch: &str) -> Result<()> {
        let Transport::Ssh(ssh) = &mut self.transport else { bail!("expected SSH transport") };
        ssh.platform = Some((os, arch.to_owned()));
        Ok(())
    }

    fn binary(&mut self, target: &Target, deadline: Option<Instant>) -> Result<Option<Vec<u8>>> {
        let declared = declared_host(target).is_some();
        if !declared && let Some(path) = &target.xtd_path {
            return helpers::explicit(path).map(Some);
        }
        if self.ssh()?.platform.is_none() {
            let out = self.capture(&["uname", "-sm"], None, deadline, true)?;
            check_connection(target, &out)?;
            if !out.status.success() {
                if declared {
                    return Err(anyhow::anyhow!("unable to verify the declared host")
                        .context(crate::worker_queue::Refused("SSH platform check failed")));
                }
                return Ok(None);
            }
            let (os, arch) = Self::platform(&out.stdout)?;
            self.remember_platform(os, arch)?;
        }
        let (os, arch) = self.ssh()?.platform.as_ref().context("missing SSH platform")?;
        verify_host(target, os, arch)?;
        if let Some(path) = &target.xtd_path {
            return helpers::explicit(path).map(Some);
        }
        Ok(helpers::automatic(os, arch)?.map(|worker| worker.bytes))
    }

    fn archive(
        &self,
        job: &Job,
        name: &str,
        limit: u64,
        accept: impl FnOnce(std::fs::File) -> Result<()>,
    ) -> Result<()> {
        let slot = job.slot.to_string();
        let file = tempfile::tempfile()?;
        let mut source = self.helper_command(&[name, &self.work_dir, job.workspace, &slot, job.id]);
        let mut sink = Command::new("head");
        sink.args(["-c", &(limit + 1).to_string()]).stdout(file.try_clone()?);
        proc::pipeline(&mut source, &mut sink, Some(Instant::now() + Duration::from_secs(300)))?;
        accept(file)?;
        if !self
            .cleanup_capture(&[&format!("{name}-ack"), &self.work_dir, job.workspace, &slot, job.id])
            .is_ok_and(|o| o.status.success())
        {
            eprintln!("xt: {name} archive cleanup unconfirmed for {}", job.id);
        }
        Ok(())
    }

    fn vm_image(&self, t: &Target, deadline: Option<Instant>) -> Result<Option<crate::worker_vm::Offer>> {
        if !t.worker_vm() {
            return Ok(None);
        }
        anyhow::ensure!(self.native, "VM workers require native xtd");
        let id = t.image.as_deref().context("missing worker image")?;
        let mut cmd = self.helper_command(&["vm-check", &self.work_dir, id]);
        let out = proc::output_limited(&mut cmd, None, deadline, true, 4096)?;
        anyhow::ensure!(
            out.status.success(),
            "worker VM check failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let vm: crate::worker_vm::Offer =
            serde_json::from_slice(&out.stdout).context("missing worker VM confirmation")?;
        vm.verify(t)?;
        Ok(Some(vm))
    }

    fn guest(&self, t: &Target, deadline: Option<Instant>) -> Result<Option<crate::worker_container::Guest>> {
        if !t.worker_container() {
            return Ok(None);
        }
        anyhow::ensure!(self.native, "container workers require native xtd");
        let image = t.image.as_deref().context("missing worker image")?;
        let operation = if t.image_manifest.is_some() { "container-plan" } else { "container-check" };
        let mut cmd = self.helper_command(&[operation, &self.work_dir, image]);
        let out = proc::output_limited(&mut cmd, None, deadline, true, 4096)?;
        anyhow::ensure!(
            out.status.success(),
            "worker container check failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let guest: crate::worker_container::Guest =
            serde_json::from_slice(&out.stdout).context("missing worker container confirmation")?;
        guest.verify(t)?;
        Ok(Some(guest))
    }

    pub fn probe(
        name: &str,
        target: &Target,
        state: &State,
        scan: crate::software::Scan,
        until: Option<Instant>,
    ) -> Result<crate::capacity::Reading> {
        let mut remote = Self::new(target, state)?;
        let limit = Instant::now() + Duration::from_secs(15);
        let deadline = Some(until.map_or(limit, |end| end.min(limit)));
        if let Err(e) = remote.prepare(target, None, deadline) {
            if target.wake.is_some() && proc::halt_of(&e) == Some(proc::Halt::TimedOut) {
                return Err(Unreachable.into());
            }
            return Err(e);
        }
        crate::identity::peer::ssh::sync(&remote, state, name, target, deadline)
            .context(crate::worker_queue::Refused("worker roster check failed"))?;
        use crate::software::Scan;
        let guest = remote
            .guest(target, deadline)
            .context(crate::worker_queue::Refused("worker cannot confirm the requested image"))?;
        let vm = remote
            .vm_image(target, deadline)
            .context(crate::worker_queue::Refused("worker cannot confirm the requested VM"))?;
        let scan = if target.worker_guest() { Scan::Capacity } else { scan };
        let software = !matches!(scan, Scan::Capacity);
        let mode = if !software {
            "probe"
        } else if target.toolchains {
            "managed-inventory"
        } else {
            "inventory"
        };
        let count = target.capacity().to_string();
        let mut args = vec![mode, &remote.work_dir, &count];
        let selection;
        if let Scan::Tools(tools) = scan {
            selection = tools.join(",");
            if target.toolchains {
                Scan::managed(&selection)?;
            } else {
                Scan::selected(&selection)?;
            }
            args.push(&selection);
        }
        let mut cmd = if software
            && remote.native
            && !remote.direct()
            && let Some(path) = inventory_path(target)
        {
            let script = inventory_script(path)?;
            let helper = remote.script();
            let mut words = vec!["/bin/sh", "-c", &script, "xt-inventory", &helper, "1"];
            words.extend_from_slice(&args);
            remote.command(&words)?
        } else {
            remote.helper_command(&args)
        };
        let out = proc::output(&mut cmd, None, deadline, true)?;
        check_connection(target, &out)?;
        if !out.status.success() {
            let reason = String::from_utf8_lossy(&out.stderr);
            if out.status.code() == Some(crate::worker_queue::POLICY_ERROR) {
                if remote.direct() {
                    let hint = reason
                        .trim()
                        .strip_prefix("xt: direct worker: ")
                        .filter(|s| !s.contains(char::is_control) && s.len() < 512)
                        .unwrap_or("check worker key, allowed callers, target and queue.toml");
                    return Err(
                        anyhow::anyhow!("{hint}").context(crate::worker_queue::Refused("direct worker refused probe"))
                    );
                }
                return Err(anyhow::anyhow!("check queue.toml, queue state and worker identity")
                    .context(crate::worker_queue::Refused("worker queue unavailable")));
            }
            if software && (reason.contains("expected protocol, operation") || reason.contains("unknown xtd operation"))
            {
                return Err(anyhow::Error::new(NoHelper).context("this xtd cannot report software, update xtd_path"));
            }
            if mode == "managed-inventory" {
                return Err(anyhow::anyhow!("check toolchains.toml on worker")
                    .context(crate::worker_queue::Refused("worker toolchain catalogue unavailable")));
            }
            bail!("xtd probe failed: {}", reason.trim());
        }
        let mut reading: crate::capacity::Reading = serde_json::from_slice(&out.stdout)?;
        if let Some(queue) = &reading.worker_queue {
            queue
                .minimum_runtime
                .require(crate::worker_queue::Runtime::worker(target))
                .context(crate::worker_queue::Refused("worker runtime policy mismatch"))?;
        }
        reading.image_cached = vm.as_ref().map(|_| true).or_else(|| guest.as_ref().and_then(|g| g.cached()));
        reading.vm_image = vm;
        if target.worker_guest() {
            reading.software = None;
            for slot in &mut reading.slots {
                slot.workspace = None;
                slot.cache_key = None;
            }
        }
        if software && reading.software.is_none() {
            return Err(anyhow::Error::new(NoHelper).context("xtd returned no software inventory, update xtd_path"));
        }
        Ok(reading)
    }

    pub(crate) fn relay_wake(state: &State, via: &str, target: &Target, name: &str) -> Result<bool> {
        let mut relay = Self::new(target, state)?;
        let deadline = Some(Instant::now() + Duration::from_secs(15));
        if relay.direct() {
            relay.pin_direct(deadline)?;
        } else {
            relay.prepare(target, None, deadline)?;
            crate::identity::peer::ssh::sync(&relay, state, via, target, deadline)?;
        }
        let mut args = vec!["wake", &relay.work_dir, name];
        let proof;
        let stamp;
        if let Some(worker) = &target.worker_device {
            let now = crate::time::now_s();
            proof = crate::identity::worker::sign(state, worker, via, relay.work_dir.as_ref(), &("wake", name, now))?;
            stamp = now.to_string();
            args.extend([stamp.as_str(), &proof.0, &proof.1]);
        }
        let reply = proc::output_limited(&mut relay.helper_command(&args), None, deadline, true, 4096)?;
        anyhow::ensure!(reply.status.success(), "wake relay refused or unavailable");
        match reply.stdout.as_slice() {
            b"sent\n" => Ok(true),
            b"shared\n" => Ok(false),
            _ => bail!("invalid wake relay response"),
        }
    }

    fn pin_direct(&mut self, deadline: Option<Instant>) -> Result<()> {
        let out = proc::output(&mut self.helper_command(&["version", &self.work_dir]), None, deadline, true)?;
        anyhow::ensure!(out.status.success(), "cannot pin worker version: {}", String::from_utf8_lossy(&out.stderr));
        self.pin(std::str::from_utf8(&out.stdout)?.trim(), true)
    }

    pub(crate) fn prepare(
        &mut self,
        target: &Target,
        workspace: Option<&str>,
        deadline: Option<Instant>,
    ) -> Result<()> {
        if self.direct() {
            if workspace.is_some() {
                self.pin_direct(deadline)?;
            }
            return Ok(());
        }
        let repo = workspace.map(|ws| format!("{}/{ws}.git", self.work_dir)).unwrap_or_default();
        let binary = self.binary(target, deadline)?;
        if (workspace.is_none() || target.worker_guest() || target.connector().metered_machine()) && binary.is_none() {
            if self.ssh()?.platform.is_none() {
                // A failed uname gives no evidence about local worker coverage.
                return Err(anyhow::anyhow!("unable to read uname over SSH")
                    .context(crate::worker_queue::Refused("SSH platform check failed")));
            }
            return Err(NoHelper.into());
        }
        self.native = binary.is_some();
        let data = binary.as_deref().unwrap_or(RUN_SCRIPT.as_bytes());
        let digest = ring::digest::digest(&ring::digest::SHA256, data);
        let hash: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        self.helper = Some(hash.clone());
        let foreign = self.native
            && target.xtd_path.is_none()
            && self
                .ssh()?
                .platform
                .as_ref()
                .is_some_and(|(os, arch)| os != crate::config::host_os() || arch != crate::config::host_arch());
        let suffix = if self.native { "xtd" } else { "sh" };
        for mode in ["check", "install"] {
            let out = self.capture(
                &[
                    "bash",
                    "-c",
                    include_str!("install.sh"),
                    "xt-install",
                    &self.work_dir,
                    &repo,
                    &hash,
                    suffix,
                    mode,
                    if target.worker_queue { "queue" } else { "caller" },
                    if foreign { crate::WORKER_PROTOCOL } else { "" },
                ],
                (mode == "install").then_some(data),
                deadline,
                true,
            )?;
            check_connection(target, &out)?;
            if !out.status.success() {
                bail!(
                    "can't prepare {} on {}: {}",
                    self.work_dir,
                    self.host,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            if out.stdout != b"missing" {
                return Ok(());
            }
        }
        bail!("failed to install the SSH helper")
    }

    fn prepare_run(&mut self, t: &Target, workspace: &str, no_source: bool, deadline: Option<Instant>) -> Result<()> {
        if no_source && self.direct() {
            self.pin_direct(deadline)
        } else {
            self.prepare(t, (!no_source).then_some(workspace), deadline)
        }
    }

    pub fn prepare_lease(t: &Target, state: &State, workspace: &str, no_source: bool) -> Result<String> {
        let mut remote = Self::new(t, state)?;
        remote.prepare_run(t, workspace, no_source, Some(Instant::now() + Duration::from_secs(30)))?;
        anyhow::ensure!(remote.native, "an SSH lease requires native xtd on this host");
        remote.helper.context("missing SSH lease helper")
    }

    pub(crate) fn pin(&mut self, hash: &str, interruptible: bool) -> Result<()> {
        anyhow::ensure!(hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()), "invalid SSH lease helper");
        if self.direct() {
            self.helper = Some(hash.to_owned());
            return Ok(());
        }
        let out = self.capture(
            &["bash", "-c", include_str!("install.sh"), "xt-install", &self.work_dir, "", hash, "xtd", "check"],
            None,
            Some(Instant::now() + Duration::from_secs(15)),
            interruptible,
        )?;
        anyhow::ensure!(out.status.success() && out.stdout.is_empty(), "missing or changed SSH lease helper");
        self.native = true;
        self.helper = Some(hash.to_owned());
        Ok(())
    }

    pub(crate) fn shared_session(t: &Target, state: &State, id: Option<&str>) -> Result<Command> {
        let mut remote = Self::new(t, state)?;
        anyhow::ensure!(remote.direct(), "expected a direct worker");
        remote.pin_direct(Some(Instant::now() + Duration::from_secs(15)))?;
        Ok(match id {
            Some(id) => match crate::terminal::interactive_size() {
                Some((rows, cols)) => {
                    remote.helper_command(&["restore", &remote.work_dir, id, &rows.to_string(), &cols.to_string()])
                }
                None => remote.helper_command(&["attach", &remote.work_dir, id]),
            },
            None => remote.helper_command(&["sessions", &remote.work_dir]),
        })
    }

    pub fn keys(t: &Target, state: &State, l: &crate::lease::Lease, id: &str, sync: bool) -> Result<Command> {
        let ssh = l.ssh.as_ref().context("not an SSH terminal")?;
        ssh.verify(t)?;
        let mut remote = Self::new(t, state)?;
        remote.pin(&ssh.helper, true)?;
        Ok(remote.helper_command(&[
            if sync { "keys-view" } else { "keys" },
            &remote.work_dir,
            &l.workspace,
            &l.slot.to_string(),
            id,
        ]))
    }

    pub fn reservation_command(t: &Target, state: &State, l: &crate::lease::Lease, release: bool) -> Result<Command> {
        let ssh = l.ssh.as_ref().context("missing SSH reservation")?;
        ssh.verify(t)?;
        let mut remote = Self::new(t, state)?;
        remote.pin(&ssh.helper, !release)?;
        let slot = l.slot.to_string();
        let ttl = l.expires_us.saturating_sub(crate::time::now_us()).to_string();
        let idle = l.idle_us.to_string();
        let mode = if release {
            "release"
        } else if l.foreground() {
            crate::worker_queue::STREAM_RESERVE
        } else {
            "reserve"
        };
        let mut args = vec![mode, &remote.work_dir, &l.workspace, &slot, &l.id];
        let turn;
        let signature;
        if !release {
            args.extend([ttl.as_str(), idle.as_str()]);
            turn = crate::worker_queue::turn(state, &l.id, &l.target, t, l.slot)?;
            if let Some(value) = turn.as_deref() {
                args.push(value);
                if let Some(device) = &t.worker_device {
                    let launch = crate::worker_queue::Launch::reserve(
                        &l.workspace,
                        l.slot,
                        &l.id,
                        (ttl.parse()?, l.idle_us),
                        l.foreground(),
                        Some(value),
                        None,
                    );
                    signature = crate::identity::worker::sign(
                        state,
                        device,
                        &l.target,
                        remote.work_dir.as_ref(),
                        &launch.operation,
                    )?
                    .1;
                    args.push(&signature);
                }
            }
        }
        Ok(remote.helper_command(&args))
    }

    pub fn reservation(t: &Target, state: &State, l: &crate::lease::Lease, release: bool) -> Result<()> {
        let out = proc::output(
            &mut Self::reservation_command(t, state, l, release)?,
            None,
            Some(Instant::now() + Duration::from_secs(20)),
            !release,
        )?;
        let expected = if release { "released" } else { "held" };
        anyhow::ensure!(
            out.status.success() && out.stdout == format!("{expected} {}\n", l.id).as_bytes(),
            "no {expected} confirmation from {} for {}: {}",
            l.target,
            l.id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    pub fn recover(t: &Target, state: &State, workspace: &str, slot: u32, id: &str) -> Result<()> {
        let mut remote = Self::new(t, state)?;
        let Some(record) = Execution::load(state, id, t)? else {
            remote.helper = None;
            return remote.cancel(workspace, slot, id);
        };
        match record.phase {
            Phase::Discharged => return Ok(()),
            Phase::Prepared => (), // no command could have been sent
            Phase::Intended | Phase::Unresolved => {
                if record.native {
                    remote.pin(&record.helper, false)?;
                } else {
                    remote.helper = Some(record.helper);
                }
                remote.cancel(workspace, slot, id)?;
            }
        }
        Execution::transition(state, id, t, Phase::Discharged)
    }

    fn cancel(&self, workspace: &str, slot: u32, run: &str) -> Result<()> {
        let out = self.cleanup_capture(&["cancel", &self.work_dir, workspace, &slot.to_string(), run])?;
        if !out.status.success() {
            bail!("couldn't stop run {run} on {}: {}", self.host, String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// "exit N", "running" or "unknown".
    fn status(&self, workspace: &str, slot: u32, run: &str) -> Result<String> {
        let out = self.cleanup_capture(&["status", &self.work_dir, workspace, &slot.to_string(), run])?;
        if !out.status.success() {
            bail!("can't reach {}", self.host);
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

/// The slot's directory on the host.
pub fn slot_dir(target: &Target, workspace: &str, slot: u32) -> String {
    format!("{}/{workspace}/s{slot}", target.work_dir.as_deref().unwrap_or_default())
}

pub fn run(remote: Remote, job: &Job, sig: &Signals) -> Result<Outcome> {
    execute(remote, job, sig, None, || Ok(()))
}

/// The checkout and setup run with the worker's command gate closed. Only
/// the byte sent after on_ready and the durable intent can open that gate.
pub fn offer(
    job: &Job,
    sig: &Signals,
    tool: &str,
    path: &std::ffi::OsStr,
    on_ready: impl FnOnce() -> Result<()>,
) -> Result<Outcome> {
    let mut remote = Remote::new(job.target, job.state)?;
    remote.path = Some(path.to_owned());
    execute(remote, job, sig, Some(tool), on_ready)
}

fn ready(child: &mut std::process::Child, id: &str, deadline: Option<Instant>) -> Result<()> {
    let stdout = child.stdout.as_mut().context("missing SSH stdout")?;
    let stderr = child.stderr.as_mut().context("missing SSH stderr")?;
    let mut fds =
        [stdout.as_raw_fd(), stderr.as_raw_fd()].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    let expected = format!("ready {id}\n");
    let mut frame = vec![0; expected.len()];
    let mut offset = 0;
    while offset < frame.len() {
        proc::check(deadline)?;
        // SAFETY: both pipes are borrowed throughout this call.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, 50) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        if fds[1].revents != 0 && stderr.read(&mut [0; 8192])? == 0 {
            fds[1].fd = -1;
        }
        if fds[0].revents != 0 {
            let n = stdout.read(&mut frame[offset..])?;
            anyhow::ensure!(n > 0, "worker declined");
            offset += n;
            anyhow::ensure!(expected.as_bytes().starts_with(&frame[..offset]), "unexpected worker response");
        }
    }
    Ok(())
}

struct PendingRef<'a> {
    remote: &'a Remote,
    workspace: &'a str,
    run: &'a str,
    commit: &'a str,
    active: bool,
}

impl Drop for PendingRef<'_> {
    fn drop(&mut self) {
        if self.active {
            if self.remote.direct() {
                let _ = self.remote.cleanup_capture(&[
                    "unpin",
                    &self.remote.work_dir,
                    self.workspace,
                    self.run,
                    self.commit,
                ]);
                return;
            }
            let _ = self.remote.capture(
                &[
                    "git",
                    "--git-dir",
                    &format!("{}/{}.git", self.remote.work_dir, self.workspace),
                    "update-ref",
                    "-d",
                    &format!("refs/heads/xt/{}", self.run),
                    self.commit,
                ],
                None,
                Some(Instant::now() + Duration::from_secs(3)),
                false,
            );
        }
    }
}

#[derive(Debug)]
pub(crate) struct Preempted;
impl std::fmt::Display for Preempted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("lent VM returned to its owner")
    }
}
impl std::error::Error for Preempted {}

pub(super) fn receipt(
    job: &Job,
    status: &str,
    native: bool,
    offer: Option<&crate::worker_vm::Offer>,
) -> Result<(i32, bool)> {
    let mut preempted = false;
    let mut lines = status.lines();
    let code = lines.next().and_then(|s| s.strip_prefix("exit ")).context("missing exit")?.trim().parse()?;
    if native {
        let receipt = lines.next().context("missing xtd receipt")?;
        let usage: serde_json::Value = serde_json::from_str(receipt)?;
        anyhow::ensure!(
            usage["run"] == job.id
                && usage["exit"] == code
                && usage["workspace"] == job.workspace
                && usage["no_source"].as_bool().unwrap_or(false) == job.no_source,
            "wrong xtd receipt"
        );
        if let Some(flag) = usage.get("preempted") {
            anyhow::ensure!(
                flag == true
                    && job.target.worker_vm()
                    && code == crate::run::CANNOT_RUN
                    && usage.get("results").is_none()
                    && usage.get("guest-files").is_none(),
                "invalid preemption receipt"
            );
            preempted = true;
        }
        if job.target.worker_vm() {
            let vm: crate::worker_vm::Offer =
                serde_json::from_value(usage["vm_image"].clone()).context("missing worker VM receipt")?;
            vm.verify(job.target)?;
            anyhow::ensure!(Some(&vm) == offer, "worker VM receipt does not match the launch");
            anyhow::ensure!(
                usage["containment"] == "vm"
                    && usage["offline"] == true
                    && usage["removed"] == true
                    && usage["image"] == vm.id
                    && usage["arch"] == "x64"
                    && usage.get("image_manifest").is_none()
                    && usage.get("image_pulled").is_none(),
                "wrong worker VM receipt"
            );
        }
        if job.target.worker_container() {
            anyhow::ensure!(
                usage["containment"] == "container"
                    && usage["offline"] == true
                    && usage["removed"] == true
                    && usage["image"].as_str() == job.target.image.as_deref()
                    && usage["image_manifest"].as_str() == job.target.image_manifest.as_deref()
                    && (job.target.image_manifest.is_none() || usage["image_pulled"].is_boolean())
                    && job.target.arch.as_ref().is_none_or(|a| usage["arch"] == *a),
                "wrong worker container receipt"
            );
        }
        if !job.toolchains.is_empty() {
            anyhow::ensure!(
                usage["toolchains"] == serde_json::to_value(job.toolchains)?,
                "worker did not verify selected toolchains"
            );
        }
        if job.tty {
            let length = job.log.lock().map_err(|_| anyhow::anyhow!("terminal log unavailable"))?.metadata()?.len();
            anyhow::ensure!(usage["terminal_bytes"] == length, "incomplete worker terminal output");
        }
        crate::state::write_atomic(&job.state.run_dir(job.id).join("usage.json"), receipt.as_bytes())?;
    }
    Ok((code, preempted))
}

// Exactly one launch. Subsequent connections can only read the existing
// transcript from a byte offset, or write input to the existing terminal.
fn terminal(remote: &Remote, job: &Job, sig: &Signals, request: &[u8], mut ports: ports::Ports) -> Result<i32> {
    let slot = job.slot.to_string();
    let command = |op: &str| remote.helper_command(&[op, &remote.work_dir, job.workspace, &slot, job.id]);
    let startup = Instant::now() + Duration::from_secs(25);
    let sent = proc::output(
        &mut command("terminal"),
        Some(request),
        Some(job.deadline.map_or(startup, |end| end.min(startup))),
        true,
    )?;
    let view =
        remote.direct() && sent.status.success() && sent.stdout == format!("ready {} view-v1\n", job.id).as_bytes();
    if !view && (!sent.status.success() || sent.stdout != format!("ready {}\n", job.id).as_bytes()) {
        let status = remote.status(job.workspace, job.slot, job.id)?;
        anyhow::ensure!(
            status == "running" || status.starts_with("exit "),
            "worker terminal failed to start: {}",
            String::from_utf8_lossy(&sent.stderr).trim()
        );
    }
    let mut foreground = if job.session {
        let ready = if view { format!("{} view-v1", job.id) } else { job.id.to_owned() };
        crate::state::write_atomic(&job.state.run_dir(job.id).join("remote-ready"), ready.as_bytes())?;
        None
    } else {
        Some(crate::terminal::foreground(command("keys"))?)
    };
    let mut delay = Duration::from_millis(100);
    loop {
        proc::check(job.deadline)?;
        let offset = job.log.lock().map_err(|_| anyhow::anyhow!("terminal log unavailable"))?.metadata()?.len();
        let mut child = remote
            .helper_command(&["follow", &remote.work_dir, job.workspace, &slot, job.id, &offset.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let reader = tee(child.stdout.take().context("missing terminal output")?, Stream::Out, job.log.clone());
        let waited = loop {
            ports.poll(remote, job);
            let check = Instant::now() + Duration::from_millis(50);
            let waited = wait_child(&mut child, sig, Some(job.deadline.map_or(check, |d| d.min(check))));
            if matches!(waited, Ok(Waited::Deadline)) && proc::check(job.deadline).is_ok() {
                if let Some(keys) = foreground.as_mut()
                    && keys.disconnected().unwrap_or(true)
                {
                    break Err(anyhow::anyhow!("worker terminal input disconnected"));
                }
                continue;
            }
            break waited;
        };
        if !matches!(waited, Ok(Waited::Exited(_))) {
            proc::terminate(&mut child);
        }
        anyhow::ensure!(join_all(vec![reader]), "worker terminal reader did not drain");
        let waited = waited?;
        proc::check(job.deadline)?;
        if let Waited::Exited(status) = waited {
            if status.success() {
                if let Ok(s) = remote.status(job.workspace, job.slot, job.id)
                    && s.starts_with("exit ")
                {
                    let (code, _) = receipt(job, &s, true, None)?;
                    if !remote
                        .cleanup_capture(&["terminal-ack", &remote.work_dir, job.workspace, &slot, job.id])
                        .is_ok_and(|out| out.status.success())
                    {
                        eprintln!("xt: remote terminal log cleanup unconfirmed for {}", job.id);
                    }
                    return Ok(code);
                }
            } else if status.code() == Some(125) || (remote.direct() && status.code() != Some(255)) {
                bail!("remote terminal no longer available");
            }
        }
        let until = Instant::now() + delay;
        while Instant::now() < until {
            ports.poll(remote, job);
            proc::check(job.deadline)?;
            std::thread::sleep(Duration::from_millis(50));
        }
        delay = (delay * 2).min(Duration::from_secs(3));
    }
}

fn execute(
    mut remote: Remote,
    job: &Job,
    sig: &Signals,
    tool: Option<&str>,
    on_ready: impl FnOnce() -> Result<()>,
) -> Result<Outcome> {
    let commit = if job.no_source {
        anyhow::ensure!(job.repo.is_none() && job.snapshot.is_none() && tool.is_none(), "unexpected source");
        ""
    } else {
        job.snapshot.context("no snapshot")?.commit.as_str()
    };
    let ws = job.workspace;
    let slot = job.slot.to_string();
    let leased = job.lease.and_then(|l| l.ssh.as_ref().map(|ssh| (&l.id, ssh)));
    let reuse = leased.is_some_and(|(_, s)| s.reuse());
    if let Some((_, ssh)) = leased {
        ssh.verify(job.target)?;
        remote.pin(&ssh.helper, true)?;
        crate::identity::peer::ssh::sync(&remote, job.state, job.target_name, job.target, job.deadline)?;
    } else {
        remote.prepare_run(job.target, ws, job.no_source, job.deadline)?;
        job.startup.ready();
    }

    anyhow::ensure!(
        remote.native || job.env.secrets.is_empty(),
        "keychain secrets require native xtd on this SSH target"
    );
    anyhow::ensure!(remote.native || !job.results.enabled(), "results require native xtd on this SSH target");
    anyhow::ensure!(remote.native || !job.target.worker_queue, "worker queue requires native xtd");
    anyhow::ensure!(
        job.toolchains.is_empty() || (remote.native && job.target.toolchains && tool.is_none()),
        "toolchains require an explicit native worker job"
    );
    let guest = remote.guest(job.target, job.deadline)?;
    let vm = remote.vm_image(job.target, job.deadline)?;
    let isolated = vm.is_some() || guest.is_some();
    if vm.is_some() {
        job.results.offline()?;
    }
    if isolated {
        anyhow::ensure!(
            job.toolchains.is_empty()
                && job.env.provider_secrets.is_none()
                && tool.is_none()
                && !job.tty
                && leased.is_none()
                && job.env.secrets.is_empty(),
            "unsupported worker guest request"
        );
    }
    let offered = tool.is_some();
    anyhow::ensure!(!offered || remote.native, "worker lacks launch gate");
    let deadline = if offered { None } else { job.deadline };
    let mut pending = PendingRef { remote: &remote, workspace: ws, run: job.id, commit, active: false };
    if !reuse && !job.no_source {
        let repo = job.repo.context("missing source repository")?;
        if remote.direct() {
            pending.active = true;
            remote.pack_snapshot(repo.object_root(), ws, job.id, commit, job.deadline)?;
        } else {
            let mut push = Command::new("git");
            if let Some(path) = &remote.path {
                push.env("PATH", path);
            }
            remote.strip_adapter_env(&mut push);
            push.arg("-C")
                .arg(repo.object_root())
                .args(["push", "--quiet", "--no-verify"])
                .arg(remote.git_url(&format!("{}/{ws}.git", remote.work_dir))?)
                .arg(format!("{}:refs/heads/xt/{}", commit, job.id))
                .env("GIT_SSH_COMMAND", remote.git_ssh_command()?)
                .env("GIT_SSH_VARIANT", "ssh");
            pending.active = isolated || offered || leased.is_some() || !job.toolchains.is_empty();
            let push = proc::output(&mut push, None, job.deadline, true)?;
            if !push.status.success() {
                bail!(
                    "couldn't send the snapshot to {}: {}",
                    job.target_name,
                    String::from_utf8_lossy(&push.stderr).trim()
                );
            }
        }
    }
    let setup = job.target.setup.clone().unwrap_or_default();
    let mut words = vec![
        if vm.is_some() {
            "run-vm"
        } else if guest.is_some() {
            "run-container"
        } else if offered {
            "offer"
        } else {
            "run"
        },
        &remote.work_dir,
        ws,
        &slot,
        job.id,
    ];
    if !remote.native {
        words.extend([commit, job.rel, &setup, job.line]);
    }
    proc::check(job.deadline)?;
    let mut environment = if remote.native {
        let mut request = serde_json::json!({
            "commit": commit,
            "directory": job.rel,
            "setup": setup,
            "command": job.line,
            "env": job.env.script(),
            "timeout_ms": deadline.map(|d| d.saturating_duration_since(Instant::now()).as_millis().min(u64::MAX as u128) as u64),
        });
        if let Some(v) = &vm {
            request["vm"] = serde_json::to_value(v)?;
            request["fetch"] = serde_json::to_value(job.fetch)?;
        }
        if let Some(g) = &guest {
            request["guest"] = serde_json::to_value(g)?;
            request["fetch"] = serde_json::to_value(job.fetch)?;
        }
        if job.no_source {
            request["no_source"] = true.into();
        }
        if leased.is_none()
            && let Some(turn) = crate::worker_queue::turn(job.state, job.id, job.target_name, job.target, job.slot)?
        {
            request["turn"] = turn.into();
        }
        if job.results.enabled() {
            request["results"] = serde_json::to_value(&job.results)?;
        }
        if let Some((id, _)) = leased {
            request["lease"] = id.as_str().into();
            if job.target.worker_queue {
                let demand = crate::worker_queue::JobDemand::from_meta(&job.state.read_meta(job.id)?);
                request["lease_demand"] = serde_json::to_value(demand)?;
            }
            request["reuse"] = reuse.into();
            request["session"] = job.session.into();
            if remote.direct()
                && job.session
                && let Some(lease) = job.lease
                && !lease.share.is_empty()
            {
                request["share"] = serde_json::to_value(&lease.share)?;
            }
            if let Some(lease) = job.lease
                && !lease.ports.is_empty()
            {
                request["ports"] = lease.ports.iter().map(|p| serde_json::Value::from(p.remote)).collect();
            }
        }
        if let Some(tool) = tool {
            request["tool"] = tool.into();
        }
        if !job.toolchains.is_empty() {
            request["toolchains"] = serde_json::to_value(job.toolchains)?;
        }
        if let Some(key) = job.cache_key {
            request["cache_key"] = key.into();
        }
        let body = serde_json::to_vec(&request)?;
        if let Some(device) = &job.target.worker_device {
            let mode = if job.tty { "terminal" } else { words[0] };
            let signature = if job.session && job.lease.is_some_and(|l| l.principal.is_some()) {
                crate::identity::worker::session_signature(&body)?
            } else {
                let op = crate::identity::worker::command(mode, ws, job.slot, job.id, &body);
                crate::identity::worker::sign(job.state, device, job.target_name, remote.work_dir.as_ref(), &op)?.1
            };
            let mut frame = format!("signed-v1 {signature}\n").into_bytes();
            frame.extend_from_slice(&body);
            frame
        } else {
            body
        }
    } else {
        job.env.script().into_bytes()
    };
    environment.push(0);
    let intend = || {
        Execution::intend(
            job.state,
            job.id,
            job.target,
            remote.helper.clone().context("missing worker helper")?,
            remote.native,
        )
    };
    let ports = ports::Ports::bind(job)?;
    if !offered {
        intend()?;
    }
    let discharge = || Execution::transition(job.state, job.id, job.target, Phase::Discharged);
    let outcome = if job.tty {
        anyhow::ensure!(leased.is_some(), "worker terminal needs a lease");
        let result = terminal(&remote, job, sig, &environment, ports);
        match result {
            Ok(code) => {
                discharge()?;
                pending.active = false;
                Outcome::Exited(code)
            }
            Err(e) => {
                if remote.cancel(ws, job.slot, job.id).is_ok() {
                    discharge()?;
                }
                return Err(e);
            }
        }
    } else {
        let mut child = match remote
            .helper_command(&words)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .context("cannot start worker transport")
        {
            Ok(child) => child,
            Err(e) => {
                if !offered {
                    discharge()?;
                }
                return Err(e);
            }
        };
        if offered {
            let preflight = (|| {
                proc::feed(&mut child, &environment, job.deadline)?;
                ready(&mut child, job.id, job.deadline)?;
                pending.active = false;
                proc::check(job.deadline)?;
                on_ready()?;
                intend()
            })();
            if let Err(e) = preflight {
                drop(child.stdin.take());
                if wait_for(&mut child, Duration::from_millis(500))?.is_none() {
                    proc::terminate(&mut child);
                }
                return Err(e);
            }
            environment = vec![b'!'];
        }
        let handles = vec![
            tee(child.stdout.take().context("no stdout")?, Stream::Out, job.log.clone()),
            tee(child.stderr.take().context("no stderr")?, Stream::Err, job.log.clone()),
        ];

        let stop = |child: &mut std::process::Child| -> Result<()> {
            if let Err(e) = remote.cancel(ws, job.slot, job.id) {
                eprintln!("xt: {e:#}");
            } else {
                discharge()?;
            }
            if wait_for(child, Duration::from_secs(2))?.is_none() {
                proc::terminate(child);
            }
            Ok(())
        };
        if let Err(e) = proc::feed(&mut child, &environment, job.deadline) {
            let _ = stop(&mut child);
            join_all(handles);
            return Err(e);
        }
        let waited = wait_child(&mut child, sig, deadline)?;
        let outcome: Result<Outcome> = match waited {
            Waited::Stop(_) => stop(&mut child).map(|_| Outcome::Cancelled),
            Waited::Deadline => stop(&mut child).map(|_| Outcome::TimedOut),
            Waited::Exited(status) if !remote.native && status.code().is_some_and(|c| c != 255) => {
                discharge()?;
                Ok(Outcome::Exited(exit_code(status)))
            }
            // A disconnected SSH client and a legitimate exit 255 look alike.
            // xtd records the exit after confirming the group and secrets are gone.
            Waited::Exited(status) => match remote.status(ws, job.slot, job.id) {
                Ok(s) if s.starts_with("exit ") => {
                    let (code, preempted) = receipt(job, &s, remote.native, vm.as_ref())?;
                    discharge()?;
                    pending.active = false;

                    anyhow::ensure!(!offered || status.code() == Some(code), "worker stream lost for {}", job.id);
                    if preempted { Err(Preempted.into()) } else { Ok(Outcome::Exited(code)) }
                }
                Ok(s) if s == "running" => {
                    remote.cancel(ws, job.slot, job.id)?;
                    discharge()?;
                    Err(anyhow::anyhow!("lost the connection to {}; the run there was stopped", job.target_name))
                }
                _ => {
                    if remote.cancel(ws, job.slot, job.id).is_ok() {
                        discharge()?;
                    }
                    Err(anyhow::anyhow!(
                        "lost the connection to {} (transport exit {})",
                        job.target_name,
                        exit_code(status)
                    ))
                }
            },
        };
        let complete = join_all(handles);
        let outcome = outcome?;
        anyhow::ensure!(!offered || complete, "worker output incomplete for {}", job.id);

        outcome
    };
    if let Outcome::Exited(code) = outcome
        && job.results.enabled()
        && let Err(e) =
            remote.archive(job, "results", crate::results::MAX_ARCHIVE, |file| crate::results::accept(job, code, file))
    {
        crate::results::transport_error(job, code, e);
    }
    if !job.fetch.is_empty() && !matches!(outcome, Outcome::Cancelled) {
        if isolated {
            if matches!(outcome, Outcome::Exited(_))
                && let Err(e) = remote.archive(job, "guest-files", crate::worker_container::MAX_FETCH, |file| {
                    crate::worker_container::accept(file, &job.fetch_dir(), job.fetch)
                })
            {
                if matches!(outcome, Outcome::Exited(0)) {
                    return Err(e);
                }
                eprintln!("xt: could not retrieve guest files: {e:#}");
            }
            return Ok(outcome);
        }
        if offered {
            let mut args = vec!["outputs", &remote.work_dir, ws, &slot, job.id, job.rel];
            args.extend(job.fetch.iter().map(String::as_str));
            if let Err(error) = crate::overflow::collect(remote.helper_command(&args), &job.fetch_dir(), job.fetch) {
                if matches!(outcome, Outcome::Exited(0)) {
                    return Err(error);
                }
                // A failing compiler often produces no artifact. Keep its
                // meaningful exit status even if there is nothing to fetch.
                eprintln!("xt: {error:#}");
            }
            return Ok(outcome);
        }
        let dir = format!(
            "{}/{}/{}",
            slot_dir(job.target, ws, job.slot),
            if job.no_source { "machine" } else { "src" },
            job.rel
        );
        let mut words: Vec<&str> = vec!["fetch", &dir];
        words.extend(job.fetch.iter().map(String::as_str));
        if let Err(e) = fetch_with(remote.helper_command(&words), &job.fetch_dir(), job.deadline) {
            eprintln!("xt: {e:#}");
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_shares_connections_only_where_its_socket_path_fits() {
        use std::os::unix::fs::MetadataExt;
        let short = std::path::Path::new("/Users/u/.local/state/crosstown");
        assert_eq!(control_dir(short).unwrap(), short.join("ssh"));
        // A state dir this deep would make a socket path ssh refuses (104 bytes on macOS).
        let deep = std::path::PathBuf::from(format!("/Users/u/{}/state", "d".repeat(60)));
        let dir = control_dir(&deep).expect("a private dir under /tmp");
        assert!(dir.to_string_lossy().starts_with("/tmp/xt-"), "{}", dir.display());
        let m = std::fs::symlink_metadata(&dir).unwrap();
        assert_eq!(m.mode() & 0o777, 0o700);
        assert!(dir.as_os_str().len() + 41 + 17 < 104);
    }
}
