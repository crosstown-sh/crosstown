//! The tray is an API client. It owns the lifetime of any console it starts.
//! Exchange links over a pipe. Never log them or use them as xt arguments.
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

/// An admin console ends after this long without use from its page or the
/// menu. The console enforces it. A session in use has no other limit.
pub const ADMIN_IDLE: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    Read,
    Demo,
    Setup,
    Connections,
    Probes,
    Billing,
    LoginQueue,
    Approvals,
}

impl Scope {
    fn admin(self) -> bool {
        !matches!(self, Scope::Read | Scope::Demo)
    }
}

struct Parent(Child);

impl Drop for Parent {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Console {
    base: String,
    token: Zeroizing<String>,
    http: ureq::Agent,
    parent: Option<std::sync::Mutex<Parent>>,
}

pub fn hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn valid_id(s: &str) -> bool {
    (s.len() == 22
        && s.bytes().enumerate().all(|(i, b)| match i {
            6 | 13 => b == b'-',
            14.. => b.is_ascii_hexdigit() && !b.is_ascii_uppercase(),
            _ => b.is_ascii_digit(),
        }))
        || s.strip_prefix("demo-")
            .is_some_and(|n| !n.is_empty() && n.len() <= 6 && n.bytes().all(|c| c.is_ascii_digit()))
}

impl Console {
    pub fn from_pipe(input: impl Read) -> Result<Self> {
        let mut line = Zeroizing::new(String::new());
        BufReader::new(input.take(180)).read_line(&mut line).ok().context("cannot read private console link")?;
        Self::from_link(line.trim_end_matches(['\n', '\r']))
    }

    pub(super) fn from_link(link: &str) -> Result<Self> {
        let (base, token) = link.split_once("/#").context("expected the private link from xt ui")?;
        let port = base.strip_prefix("http://127.0.0.1:").and_then(|s| s.parse::<u16>().ok()).unwrap_or_default();
        ensure!(
            port != 0 && base == format!("http://127.0.0.1:{port}") && hex(token),
            "expected a loopback console link"
        );
        let http = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(6)))
            .build()
            .new_agent();
        Ok(Self { base: base.to_owned(), token: Zeroizing::new(token.to_owned()), http, parent: None })
    }

    pub fn start(xt: &Path, scope: Scope) -> Result<Self> {
        ensure!(!cfg!(windows), "Windows is a client only. Use --connect");
        ensure!(scope == Scope::Demo || std::env::var_os("XT_KEY").is_none(), "agent credentials cannot open the tray");
        let mut cmd = Command::new(xt);
        cmd.args(["ui", "--parent-stdin"]).env_clear();
        for name in [
            "HOME",
            "PATH",
            "TMPDIR",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
            "XT_STATE_DIR",
            "XT_CONFIG",
            "DBUS_SESSION_BUS_ADDRESS",
            "LANG",
            "LC_ALL",
        ] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        match scope {
            Scope::Read => (),
            Scope::Demo => {
                cmd.arg("--demo");
            }
            Scope::Connections => {
                cmd.arg("--connections");
                if let Some(sock) = std::env::var_os("SSH_AUTH_SOCK") {
                    cmd.env("SSH_AUTH_SOCK", sock);
                }
            }
            Scope::Setup => {
                cmd.arg("--onboard");
            }
            Scope::LoginQueue => {
                cmd.arg("--login-queue");
            }
            Scope::Billing => {
                cmd.arg("--billing");
            }
            Scope::Probes => {
                cmd.arg("--probes");
                if let Some(sock) = std::env::var_os("SSH_AUTH_SOCK") {
                    cmd.env("SSH_AUTH_SOCK", sock);
                }
            }
            Scope::Approvals => {
                cmd.arg("--approvals");
            }
        }
        if scope.admin() {
            cmd.arg(format!("--idle-timeout={}", ADMIN_IDLE.as_secs()));
        }
        let mut parent = Parent(
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("could not start xt ui beside xt-tray")?,
        );
        let pipe = parent.0.stdout.take().context("no console pipe")?;
        let (send, recv) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = send.send(Self::from_pipe(pipe));
        });
        let mut client = recv
            .recv_timeout(Duration::from_secs(12))
            .context("console startup timed out")?
            .context("console startup failed, check the configuration with xt ui")?;
        client.parent = Some(std::sync::Mutex::new(parent));
        let s = client.snapshot()?;
        ensure!(
            s["demo"] == (scope == Scope::Demo)
                && s["approvals"] == (scope == Scope::Approvals)
                && s["onboard"] == matches!(scope, Scope::Setup | Scope::Connections)
                && s["connections"] == (scope == Scope::Connections)
                && s["billing"] == (scope == Scope::Billing)
                && s["login_queue"] == (scope == Scope::LoginQueue)
                && s["probes"] == (scope == Scope::Probes)
                && s["controls"] == false
                && s["submit"] == false
                && s["pairing"] == false
                && (s["expiry"]["idle_seconds"] == ADMIN_IDLE.as_secs()) == scope.admin(),
            "unexpected console permissions"
        );
        Ok(client)
    }

    /// An owned console ends on its own after its idle deadline.
    pub fn running(&self) -> Result<()> {
        if let Some(parent) = &self.parent {
            let mut child = parent.lock().map_err(|_| anyhow::anyhow!("console unavailable"))?;
            ensure!(child.0.try_wait()?.is_none(), "console exited");
        }
        Ok(())
    }

    fn json(&self, route: &str, post: Option<(&str, Value)>) -> Result<Value> {
        self.running()?;
        let url = format!("{}{route}", self.base);
        let auth = Zeroizing::new(format!("Bearer {}", self.token.as_str()));
        let reply = match post {
            Some((revision, body)) => {
                ensure!(hex(revision), "invalid revision");
                self.http
                    .post(url)
                    .header("Authorization", auth.as_str())
                    .header("Origin", &self.base)
                    .header("If-Match", format!("\"{revision}\""))
                    .header("Content-Type", "application/json")
                    .send(body.to_string().as_bytes())
            }
            None => self.http.get(url).header("Authorization", auth.as_str()).call(),
        };
        let mut response = reply.ok().context("console unavailable")?;
        match response.status().as_u16() {
            200 => (),
            409 => bail!("settings changed, review again"),
            code => bail!("request not confirmed (HTTP {code})"),
        }
        let body: Value = response
            .body_mut()
            .with_config()
            .limit(16 * 1024 * 1024)
            .read_json()
            .ok()
            .context("invalid console response")?;
        ensure!(body["version"] == 1, "unexpected console version");
        Ok(body)
    }
    pub fn snapshot(&self) -> Result<Value> {
        let s = self.json("/v1/snapshot", None)?;
        ensure!(s["runs"].is_array() && s["leases"].is_array() && s["targets"].is_array(), "invalid snapshot");
        Ok(s)
    }
    pub fn shims(&self) -> Result<Value> {
        self.json("/v1/onboarding/shims", None)
    }
    pub fn change(&self, enabled: bool, revision: &str) -> Result<()> {
        let action = if enabled { "enable" } else { "disable" };
        let value = self.json("/v1/onboarding/shims", Some((revision, serde_json::json!({"action":action}))))?;
        ensure!(value["enabled"] == enabled, "unconfirmed switch state");
        Ok(())
    }
    pub fn open(&self, id: Option<&str>) -> Result<()> {
        self.running()?;
        let mut link = Zeroizing::new(format!("{}/#{}", self.base, self.token.as_str()));
        if let Some(id) = id {
            ensure!(matches!(id, "connections" | "tailnet") || valid_id(id), "invalid destination");
            link.push('/');
            link.push_str(id);
        }
        webbrowser::open(link.as_str()).ok().context("could not open the system browser")
    }
}

#[cfg(all(test, unix))]
impl Console {
    /// A console whose process is `child`, without a server behind the link.
    pub(crate) fn owning(child: Child) -> Self {
        let mut console = Self::from_link(&format!("http://127.0.0.1:9/#{}", "ab".repeat(32))).unwrap();
        console.parent = Some(std::sync::Mutex::new(Parent(child)));
        console
    }

    /// Ends an owned console's process, as its idle deadline would.
    pub(crate) fn stop(&self) {
        if let Some(parent) = &self.parent {
            let mut child = parent.lock().unwrap();
            let _ = child.0.kill();
            let _ = child.0.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_exact_local_links_and_run_identifiers() {
        let key = "ef".repeat(32);
        for base in [
            "https://127.0.0.1:8000",
            "http://localhost:8000",
            "http://127.0.0.1:00",
            "http://127.0.0.1:2@elsewhere",
            "http://127.0.0.1:8/other",
            "http://[::1]:8080",
            "http://127.0.0.1:1?x=",
        ] {
            assert!(Console::from_pipe(format!("{base}/#{key}").as_bytes()).is_err());
        }
        assert!(Console::from_pipe(format!("http://127.0.0.1:9080/#{key}\n").as_bytes()).is_ok());
        let good = format!("http://127.0.0.1:9080/#{key}");
        assert!(Console::from_link(&good).is_ok());
        for invalid in [
            format!("{good}\nnext"),
            format!("{good}/connections"),
            format!(" {good}"),
            format!("{good} "),
            format!("{good}\0"),
            good.to_uppercase(),
        ] {
            assert!(Console::from_link(&invalid).is_err());
        }
        assert!(valid_id("261215-010203-ef09bada"));
        assert!(!valid_id("261215-010203-e/09bada"));
        assert!(!valid_id("demo-0?x"));
    }
}
