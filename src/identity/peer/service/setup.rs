//! Manage a pre-staged system unit. No shell, privilege escalation, user
//! paths, arbitrary transient commands or caller-provided unit properties.
use super::WORK;
use crate::{identity::agent, worker_queue::Control};
use anyhow::{Context, Result, ensure};
use clap::Args;
use std::{
    fs,
    net::SocketAddr,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

const UNIT: &str = "crosstown-worker.service";
const DEFINITION: &str = include_str!("../../../../examples/worker/crosstown-worker.service");
const BINARY: &str = "/usr/local/lib/crosstown/xtd";

#[derive(Args)]
pub(crate) struct Options {
    /// Dedicated systemd worker instead of the local login queue
    #[arg(long)]
    worker: bool,
    /// Show the service definition without installing it
    #[arg(long, conflicts_with_all=["uninstall","control","pair_at"])]
    print: bool,
    /// Remove the login service or disable a drained system worker. Keep state
    #[arg(long, conflicts_with_all=["control","pair_at"])]
    uninstall: bool,
    /// Pair a new worker using a temporary private listener
    #[arg(long, requires = "worker", conflicts_with = "control")]
    pair_at: Option<SocketAddr>,
    /// Inspect or change admission without restarting the worker
    #[arg(long, requires = "worker")]
    control: Option<Control>,
}

fn transient(pair_at: Option<SocketAddr>, action: Control) -> Command {
    let mut cmd = Command::new("/usr/bin/systemd-run");
    cmd.args([
        "--system",
        "--quiet",
        "--wait",
        "--collect",
        "--service-type=exec",
        "--property=DynamicUser=yes",
        "--property=User=xt-worker",
        "--property=StateDirectory=crosstown-worker",
        "--property=StateDirectoryMode=0700",
        "--property=UMask=0077",
        "--property=NoNewPrivileges=yes",
        "--property=ProtectHome=yes",
        "--property=ProtectSystem=strict",
        "--property=PrivateTmp=yes",
        "--property=CapabilityBoundingSet=",
        "--property=LimitCORE=0",
    ]);
    if let Some(addr) = pair_at {
        cmd.args([
            "--pty",
            "--unit=crosstown-pair",
            "--property=LoadCredentialEncrypted=device:/etc/crosstown-worker/device.cred",
            "--property=LoadCredential=worker.toml:/etc/crosstown-worker/worker.toml",
            "--",
            BINARY,
            "worker-service",
            "--pair-at",
        ])
        .arg(addr.to_string());
    } else {
        let action = match action {
            Control::Drain => "drain",
            Control::Status => "status",
            Control::Resume => "resume",
            Control::PauseLending => "pause-lending",
            Control::ResumeLending => "resume-lending",
        };
        cmd.args(["--pipe", "--unit=crosstown-worker-control", "--", BINARY, "worker", action, WORK]);
    }
    cmd
}

fn control(action: Control) -> Result<serde_json::Value> {
    let output = crate::proc::output_limited(
        &mut transient(None, action),
        None,
        Some(Instant::now() + Duration::from_secs(30)),
        true,
        65536,
    )?;
    ensure!(output.status.success(), "worker control failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn drained(status: &serde_json::Value) -> bool {
    status["draining"] == true
        && status["drained"] == true
        && status["waiting"] == 0
        && ["occupied", "unresolved", "offered"].iter().all(|k| status[k].as_array().is_some_and(Vec::is_empty))
}

fn systemctl(args: &[&str]) -> Result<()> {
    ensure!(
        Command::new("/usr/bin/systemctl").args(["--system", "--no-pager"]).args(args).arg(UNIT).status()?.success(),
        "systemd could not confirm {} for {UNIT}",
        args[0]
    );
    Ok(())
}

impl Options {
    pub(crate) fn run(self) -> Result<i32> {
        if !self.worker {
            return crate::gate::service::setup(self.print, self.uninstall);
        }
        if self.print {
            print!("{DEFINITION}");
            return Ok(0);
        }
        ensure!(!agent::present() && std::env::var_os("XT_DIRECT_CALLER").is_none(), "use a local administrator");
        ensure!(cfg!(all(target_os = "linux", target_arch = "x86_64")), "installed worker requires x86-64 Linux");
        if let Some(addr) = self.pair_at {
            use std::io::IsTerminal;
            ensure!(
                super::super::super::pair::local(addr)
                    && std::io::stderr().is_terminal()
                    && std::io::stdout().is_terminal()
                    && std::io::stdin().is_terminal(),
                "pair on a private or loopback address in an interactive terminal"
            );
            ensure!(transient(Some(addr), Control::Status).status()?.success(), "worker pairing failed");
        } else if let Some(action) = self.control {
            println!("{}", control(action)?);
        } else if self.uninstall {
            let status = control(Control::Status)?;
            ensure!(drained(&status), "drain the worker first and wait for all jobs before disabling: {status}");
            systemctl(&["disable", "--now"])?;
            println!("Disabled {UNIT}. Preserved the staged unit, binaries, worker state and credentials.");
        } else {
            let path = Path::new("/etc/systemd/system").join(UNIT);
            ensure!(
                fs::read(&path).context("stage the printed unit under /etc/systemd/system first")?
                    == DEFINITION.as_bytes(),
                "system unit differs from the reviewed definition"
            );
            systemctl(&["enable", "--now"])?;
            systemctl(&["is-active", "--quiet"])?;
            println!("Enabled {UNIT}. Check the relay connection with xt targets --probe on a paired device.");
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_requires_confirmed_drain_and_no_unresolved_work() {
        let idle =
            serde_json::json!({"draining":true,"drained":true,"waiting":0,"offered":[],"occupied":[],"unresolved":[]});
        assert!(drained(&idle));
        for key in ["draining", "drained", "waiting", "offered", "occupied", "unresolved"] {
            let mut blocked = idle.clone();
            blocked[key] = match key {
                "draining" | "drained" => false.into(),
                "waiting" => 1.into(),
                _ => serde_json::json!([1]),
            };
            assert!(!drained(&blocked));
            blocked.as_object_mut().unwrap().remove(key);
            assert!(!drained(&blocked));
        }
    }

    #[test]
    fn transient_control_never_loads_the_device_secret() {
        let args = |addr| {
            transient(addr, Control::Drain).get_args().map(|s| s.to_string_lossy()).collect::<Vec<_>>().join(" ")
        };
        let pair = args(Some("127.0.0.1:0".parse().unwrap()));
        let drain = args(None);
        assert!(pair.contains("--pty") && pair.ends_with("worker-service --pair-at 127.0.0.1:0"));
        assert!(!drain.contains("Credential") && drain.ends_with(&format!("worker drain {WORK}")));
        for (action, name) in [(Control::PauseLending, "pause-lending"), (Control::ResumeLending, "resume-lending")] {
            let args = transient(None, action).get_args().map(|s| s.to_string_lossy()).collect::<Vec<_>>().join(" ");
            assert_eq!(args, drain.replace("worker drain ", &format!("worker {name} ")));
        }
        for prop in [
            "DynamicUser=yes",
            "User=xt-worker",
            "StateDirectory=crosstown-worker",
            "ProtectHome=yes",
            "LoadCredentialEncrypted=device:/etc/crosstown-worker/device.cred",
        ] {
            assert!(pair.contains(prop) && DEFINITION.lines().any(|line| line == prop));
        }
        assert!(DEFINITION.contains(&format!("ExecStart={BINARY} worker-service")));
        assert!(!DEFINITION.contains("--listen"));
    }
}
