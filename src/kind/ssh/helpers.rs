//! Check SSH helper coverage without installing anything or consulting other providers.
use super::{NoHelper, Remote, State, Target, expand_home, proc};
use crate::{
    config::{self, Config, Kind},
    identity, update,
};
use anyhow::{Context, Result, ensure};
use std::{
    fmt,
    time::{Duration, Instant},
};

pub(crate) const WORKER_PLATFORMS: [&str; 4] = ["linux-arm64", "linux-x64", "macos-arm64", "macos-x64"];

/// An explicit member lookup before a target exists. Discovery must not
/// borrow a multiplexed connection, enrol a host key or upload a helper.
pub(crate) fn discover_platform(host: &str) -> Result<(String, &'static str)> {
    let mut ssh = std::process::Command::new("ssh");
    ssh.arg("-nT");
    for option in [
        "BatchMode=yes",
        "ConnectTimeout=10",
        "ControlMaster=no",
        "ControlPath=none",
        "ForwardAgent=no",
        "ForwardX11=no",
        "ClearAllForwardings=yes",
        "PermitLocalCommand=no",
        "StrictHostKeyChecking=yes",
        "UpdateHostKeys=no",
    ] {
        ssh.args(["-o", option]);
    }
    ssh.args(["--", host, "uname -sm"]);
    let out = proc::output_limited(&mut ssh, None, Some(Instant::now() + Duration::from_secs(15)), true, 4096)?;
    ensure!(out.status.success(), "SSH platform lookup failed");
    let (os, arch) = Remote::platform(&out.stdout)?;
    let platform = format!("{os}-{arch}");
    ensure!(WORKER_PLATFORMS.contains(&platform.as_str()), "unsupported worker");
    let helper = match automatic(&os, arch) {
        Ok(Some(selected)) if update::inspect_worker(&selected.bytes, &os, arch).is_ok() => "available",
        Ok(None) => "missing",
        Ok(Some(_)) | Err(_) => "invalid",
    };
    Ok((platform, helper))
}

/// What one read-only look at a machine found. `status` is one of reachable,
/// unreachable, timed_out, auth_refused, host_key_unknown, host_key_changed,
/// host_key_mismatch or unsupported. Nothing else from SSH is kept: its
/// messages can name private hosts, users and paths.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Survey {
    pub(crate) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) memory_bytes: Option<u64>,
    /// Only for a suggested directory. Not reported.
    #[serde(skip)]
    pub(crate) home: Option<String>,
    /// Whether this installation holds a matching xtd: available, missing or invalid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) worker: Option<&'static str>,
}

/// Platform, cores, memory and home directory, always one line each, using
/// only commands every Linux and macOS host has. Zero means unknown.
const SURVEY: &str = "uname -sm; getconf _NPROCESSORS_ONLN 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 0; \
sysctl -n hw.memsize 2>/dev/null || grep '^MemTotal:' /proc/meminfo 2>/dev/null || echo 0; printf '%s\\n' \"$HOME\"";

/// Look at one machine with the member's own SSH login, as `discover_platform`
/// does, within `limit`. With `pins`, accept only those host keys. Installs
/// nothing, sends no project files and starts no xtd.
pub(crate) fn survey(host: &str, pins: &[String], limit: Duration) -> Survey {
    let refused = |status| Survey { status, ..Survey::default() };
    let mut ssh = std::process::Command::new("ssh");
    ssh.arg("-nT").env("LC_ALL", "C");
    for option in [
        "BatchMode=yes",
        "ConnectTimeout=8",
        "ControlMaster=no",
        "ControlPath=none",
        "ForwardAgent=no",
        "ForwardX11=no",
        "ClearAllForwardings=yes",
        "PermitLocalCommand=no",
        "StrictHostKeyChecking=yes",
        "UpdateHostKeys=no",
    ] {
        ssh.args(["-o", option]);
    }
    // Keep the file until ssh has finished with it.
    let _file = if pins.is_empty() {
        None
    } else {
        let alias = super::pin_alias(host);
        let Ok(file) = super::pin_file(alias, pins) else { return refused("unreachable") };
        for option in super::pin_options(alias, file.path()) {
            ssh.args(["-o", &option]);
        }
        Some(file)
    };
    ssh.args(["--", host, SURVEY]);
    let out = match proc::output_limited(&mut ssh, None, Some(Instant::now() + limit), true, 4096) {
        Ok(out) => out,
        Err(e) if proc::halt_of(&e) == Some(proc::Halt::TimedOut) => return refused("timed_out"),
        Err(_) => return refused("unreachable"),
    };
    if out.status.code() == Some(255) {
        let error = String::from_utf8_lossy(&out.stderr);
        return refused(if error.contains("Host key verification failed") {
            if !pins.is_empty() {
                "host_key_mismatch"
            } else if error.contains("HOST IDENTIFICATION HAS CHANGED") || error.contains("has changed") {
                "host_key_changed"
            } else {
                "host_key_unknown"
            }
        } else if error.contains("Permission denied") || error.contains("Too many authentication failures") {
            "auth_refused"
        } else {
            "unreachable"
        });
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let Some((os, arch)) = lines.next().and_then(|l| Remote::platform(l.as_bytes()).ok()) else {
        return refused("unsupported");
    };
    let platform = format!("{os}-{arch}");
    if !out.status.success() || !WORKER_PLATFORMS.contains(&platform.as_str()) {
        return Survey { platform: Some(platform), ..refused("unsupported") };
    }
    let cpus = lines.next().and_then(|l| l.trim().parse::<u32>().ok()).filter(|n| (1..=65536).contains(n));
    let memory_bytes = lines.next().and_then(memory).filter(|n| *n > 0);
    let home = lines.next().map(str::trim).filter(|h| {
        h.starts_with('/') && h.len() <= 512 && !h.chars().any(char::is_control) && !h.split('/').any(|s| s == "..")
    });
    let worker = match automatic(&os, arch) {
        Ok(Some(selected)) if update::inspect_worker(&selected.bytes, &os, arch).is_ok() => "available",
        Ok(None) => "missing",
        Ok(Some(_)) | Err(_) => "invalid",
    };
    Survey {
        status: "reachable",
        platform: Some(platform),
        cpus,
        memory_bytes,
        home: home.map(str::to_owned),
        worker: Some(worker),
    }
}

/// `hw.memsize` in bytes, or Linux's `MemTotal:  N kB`.
fn memory(line: &str) -> Option<u64> {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix("MemTotal:") {
        let kib = rest.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
        return kib.checked_mul(1024);
    }
    line.parse().ok()
}

pub(super) fn explicit(path: &str) -> Result<Vec<u8>> {
    std::fs::read(expand_home(path)).context(NoHelper).context("can't read xtd_path")
}

pub(super) fn automatic(os: &str, arch: &str) -> Result<Option<update::Selected>> {
    let exe = std::env::current_exe()?.canonicalize()?;
    update::ssh_worker(&exe, os, arch).context(NoHelper).with_context(|| format!("cannot verify {os}/{arch} worker"))
}

#[derive(serde::Serialize)]
pub(super) struct Helper<'a> {
    os: &'a str,
    arch: &'a str,
    source: &'static str,
    evidence: &'static str,
    sha256: String,
}

impl fmt::Display for Helper<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "local helper present ({}/{}, {}, {}, sha256 {})",
            self.os, self.arch, self.source, self.evidence, self.sha256
        )
    }
}

pub(super) fn audit<'a>(target: &Target, os: &'a str, arch: &'a str) -> Result<Helper<'a>> {
    super::verify_host(target, os, arch)?;
    let (source, bytes) = if let Some(path) = &target.xtd_path {
        ("xtd_path", explicit(path)?)
    } else {
        let selection = automatic(os,arch)?.with_context(|| {
            format!("need a native {os}/{arch} xtd. Include this worker in the signed release or set xtd_path to its local path")
        })?;
        (selection.source, selection.bytes)
    };
    let evidence = update::inspect_worker(&bytes, os, arch)?;
    let sha256 = identity::hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref());
    Ok(Helper { os, arch, source, evidence, sha256 })
}

fn platform(t: &Target, state: Option<&State>) -> Result<(String, String)> {
    if let Some(state) = state {
        let remote = Remote::new(t, state)?;
        let out = proc::output_limited(
            &mut remote.command(&["uname", "-sm"])?,
            None,
            Some(Instant::now() + Duration::from_secs(30)),
            true,
            4096,
        )?;
        ensure!(out.status.success(), "SSH platform check failed");
        let (os, arch) = Remote::platform(&out.stdout)?;
        return Ok((os, arch.to_owned()));
    }
    // A guest's default OS and architecture say nothing about the SSH host.
    let os = t.os.as_deref().context("host OS unknown, run xt doctor --ssh")?;
    let arch = t.arch.as_deref().context("host architecture unknown, run xt doctor --ssh")?;
    Ok((os.into(), config::worker_arch(arch).into()))
}

pub(crate) fn doctor(cfg: &Config, offline: bool, json: bool) -> Result<i32> {
    let state = if offline { None } else { Some(State::open()?) };
    let mut bad = 0;
    let mut rows = Vec::new();
    for (name, t) in &cfg.targets {
        if t.kind != Kind::Ssh {
            continue;
        }
        let result = platform(t, state.as_ref());
        let report = match &result {
            Ok((os, arch)) => audit(t, os, arch).map_err(|err| format!("{err:#}")),
            Err(err) => Err(format!("{err:#}")),
        };
        match report {
            Ok(helper) => {
                if !json {
                    println!("{name}: {helper}")
                }
                rows.push(serde_json::json!({"target":name,"helper":helper}));
            }
            Err(error) => {
                bad += 1;
                if !json {
                    println!("{name}: {error}")
                }
                rows.push(serde_json::json!({"target":name,"error":error}));
            }
        }
    }
    if json {
        println!("{}", serde_json::json!({"version":1,"offline":offline,"workers":rows,"failed":bad}));
    } else if rows.is_empty() {
        println!("No SSH targets configured");
    }
    Ok(i32::from(bad > 0))
}
