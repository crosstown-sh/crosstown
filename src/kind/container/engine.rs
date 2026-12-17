//! Work only against an explicitly configured local Unix socket. A daemon
//! is privileged. Never use the calling agent's context, credentials or flags.
use super::Receipt;
use crate::{config, proc};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Engine {
    client: String,
    socket: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) sources: Vec<super::images::Source>,
}

pub(super) fn hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn uid() -> String {
    // SAFETY: no preconditions for reading the effective IDs.
    let (u, g) = unsafe { (libc::geteuid(), libc::getegid()) };
    format!("{u}:{g}")
}

impl Engine {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            Path::new(&self.client).is_absolute() && !self.client.contains(char::is_control),
            "client must be an absolute path"
        );
        ensure!(
            config::expand_home(&self.socket).is_absolute()
                && !self.socket.contains(['?', '#', '%'])
                && !self.socket.contains(char::is_control),
            "socket must be a local absolute path or start with ~/"
        );
        super::images::Source::validate_all(&self.sources)
    }

    pub(super) fn cmd(&self) -> Command {
        self.configure(Command::new(&self.client))
    }

    // The worker supervisor only opens this gate after recording the
    // process group. No job strings enter the host shell.
    pub(super) fn gated(&self) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"IFS= read -r gate && [ "$gate" = go ] || exit 125
exec "$@" </dev/null"#,
            "xtd-container",
            &self.client,
        ]);
        self.configure(cmd)
    }
    fn configure(&self, mut cmd: Command) -> Command {
        cmd.current_dir("/")
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", "/var/empty")
            .env("DOCKER_CONFIG", "/var/empty")
            .arg("--host")
            .arg(format!("unix://{}", config::expand_home(&self.socket).display()));
        cmd
    }

    pub(super) fn query(&self, args: &[&str], deadline: Option<Instant>, interruptible: bool) -> Result<String> {
        let cap = Instant::now() + Duration::from_secs(if interruptible { 25 } else { 5 });
        let output = proc::output_limited(
            self.cmd().args(args),
            None,
            Some(deadline.map_or(cap, |d| d.min(cap))),
            interruptible,
            1 << 20,
        )?;
        ensure!(
            output.status.success(),
            "container engine {} {} failed. Check the local socket, image and engine permissions",
            args[0],
            args[1]
        );
        Ok(std::str::from_utf8(&output.stdout)?.trim().to_owned())
    }

    pub(super) fn destination(&self, deadline: Option<Instant>, interruptible: bool) -> Result<String> {
        let daemon = self.query(&["info", "--format", "{{.ID}}"], deadline, interruptible)?;
        ensure!(!daemon.is_empty() && daemon != "<no value>", "missing container engine identity");
        // Changing the download policy must never strand an existing job.
        let endpoint = Self { client: self.client.clone(), socket: self.socket.clone(), sources: Vec::new() };
        let bytes = serde_json::to_vec(&(&endpoint, config::expand_home(&self.socket), daemon))?;
        Ok(crate::identity::hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref()))
    }

    pub(super) fn image(&self, target: &config::Target, deadline: Option<Instant>) -> Result<String> {
        self.check_image(target.image.as_deref().context("missing image")?, target.arch.as_deref(), deadline)
    }

    pub(super) fn check_image(
        &self,
        image: &str,
        arch_required: Option<&str>,
        deadline: Option<Instant>,
    ) -> Result<String> {
        let result =
            self.query(&["image", "inspect", "--format", "{{.Id}} {{.Os}} {{.Architecture}}", image], deadline, true)?;
        let fields: Vec<_> = result.split_whitespace().collect();
        ensure!(
            fields.len() == 3 && fields[0] == image && fields[1] == "linux",
            "wrong image or unsupported operating system"
        );
        let arch = match fields[2] {
            "amd64" => "x64",
            other => other,
        };
        ensure!(arch_required.is_none_or(|wanted| wanted == arch), "image architecture {arch} does not match target");
        Ok(arch.to_string())
    }

    pub(super) fn create(&self, r: &Receipt, root: &Path, deadline: Option<Instant>) -> Result<String> {
        let path = root.to_str().context("invalid container mount path")?;
        ensure!(!path.contains([',', '"']) && !path.contains(char::is_control), "invalid container mount path");
        let user = uid();
        ensure!(!user.starts_with("0:"), "use an unprivileged account for container targets");
        let id = self.query(
            &[
                "container",
                "create",
                "--pull=never",
                "--name",
                &r.name,
                "--label",
                &format!("sh.crosstown.claim={}", r.claim),
                "--network",
                r.network(),
                "--cgroupns=private",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--read-only",
                "--tmpfs",
                "/tmp:rw,nosuid,nodev,size=512m",
                "--pids-limit=512",
                "--no-healthcheck",
                "--log-driver=none",
                "--init",
                "--user",
                &user,
                "--env",
                "HOME=/tmp",
                "--workdir",
                "/xt/src",
                "--mount",
                &format!("type=bind,src={path},dst=/xt"),
                "--entrypoint",
                "/bin/sh",
                &r.image,
                "/xt/launch",
            ],
            deadline,
            true,
        )?;
        ensure!(hex(&id), "missing immutable container identity");
        Ok(id)
    }

    fn inspect(&self, r: &Receipt, id: &str, interruptible: bool) -> Result<Value> {
        ensure!(hex(id) && r.id.as_deref().is_none_or(|v| v == id), "container ID changed");
        let json = self.query(&["container", "inspect", "--format", "{{json .}}", id], None, interruptible)?;
        let v: Value = serde_json::from_str(&json)?;
        ensure!(
            v["Id"] == id
                && v["Name"] == format!("/{}", r.name)
                && v["Config"]["Labels"]["sh.crosstown.claim"] == r.claim,
            "container ownership unconfirmed"
        );
        Ok(v)
    }

    pub(super) fn before_start(&self, r: &Receipt, id: &str, root: &Path) -> Result<()> {
        ensure!(self.destination(None, true)? == r.destination, "container engine changed before launch");
        let v = self.inspect(r, id, true)?;
        let mounts = v["Mounts"].as_array().context("missing container mounts")?;
        let mut binds = mounts.iter().filter(|m| m["Type"] == "bind");
        let bind = binds.next().context("missing container workspace")?;
        ensure!(
            binds.next().is_none()
                && bind["Destination"] == "/xt"
                && bind["Source"].as_str() == root.to_str()
                && !mounts.iter().any(|m| m["Destination"].as_str().is_some_and(|p| p.starts_with("/xt/"))),
            "container workspace changed"
        );
        let host = &v["HostConfig"];
        ensure!(
            host["CapDrop"].as_array().is_some_and(|list| list.iter().any(|c| c == "ALL" || c == "CAP_ALL"))
                && host["SecurityOpt"]
                    .as_array()
                    .is_some_and(|list| list.iter().any(|s| s == "no-new-privileges" || s == "no-new-privileges=true"))
                && host["CgroupnsMode"] == "private"
                && host["PidsLimit"] == 512,
            "container process limits unconfirmed"
        );
        ensure!(
            v["State"]["Status"] == "created"
                && v["Config"]["Image"] == r.image
                && v["Config"]["User"] == uid()
                && v["HostConfig"]["NetworkMode"] == r.network()
                && v["HostConfig"]["ReadonlyRootfs"] == true
                && v["HostConfig"]["Privileged"] == false,
            "container launch policy unconfirmed"
        );
        Ok(())
    }

    pub(super) fn exit(&self, r: &Receipt, id: &str) -> Result<i32> {
        let v = self.inspect(r, id, false)?;
        ensure!(v["State"]["Status"] == "exited" && v["State"]["Error"] == "", "container did not exit cleanly");
        Ok(v["State"]["ExitCode"].as_u64().filter(|x| *x <= 255).context("invalid container exit code")? as i32)
    }

    // Use the immutable ID when available. A lost create response can
    // only be recovered by the random name AND the independent claim.
    fn lookup(&self, r: &Receipt) -> Result<Option<String>> {
        let filter = match &r.id {
            Some(id) => {
                ensure!(hex(id), "invalid container ID");
                format!("id={id}")
            }
            None => format!("name=^/{}$", r.name),
        };
        let id = self.query(
            &["container", "ls", "--all", "--no-trunc", "--filter", &filter, "--format", "{{.ID}}"],
            None,
            false,
        )?;
        if id.is_empty() {
            return Ok(None);
        }
        self.inspect(r, &id, false)?;
        Ok(Some(id))
    }

    pub(super) fn remove(&self, r: &mut Receipt) -> Result<()> {
        ensure!(self.destination(None, false)? == r.destination, "container engine changed since launch");
        if let Some(id) = self.lookup(r)? {
            r.id = Some(id.clone());
            self.query(&["container", "rm", "--force", "--volumes", &id], None, false)?;
            ensure!(self.lookup(r)?.is_none(), "container removal unconfirmed");
        }
        r.removed = true;
        Ok(())
    }
}
