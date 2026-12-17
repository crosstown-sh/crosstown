//! Read the member's own tailnet through the local Tailscale CLI. The local
//! daemon reports what the member's authenticated control plane sent it, so
//! the device list, its tags and its published SSH host keys need no other
//! account, API key or network request. Tailscale is used when present and
//! never required.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

/// Devices with this ACL tag start selected. `--select-tag` chooses another.
pub(crate) const SELECT_TAG: &str = "tag:crosstown";

/// Where Tailscale documents its CLI, tried in order after PATH. The macOS
/// app does not put `tailscale` on PATH: its bundle executable is the CLI
/// when given arguments, and its menu can link it into /usr/local/bin.
/// Homebrew uses /opt/homebrew/bin on Apple silicon.
const FALLBACKS: &[&str] = &[
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];

/// Why the tailnet could not be read, in words a member can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Problem {
    Missing,
    NotRunning,
    LoggedOut,
    Stopped,
    Unreadable,
}

impl Problem {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Problem::Missing => {
                "Tailscale isn't installed on this computer. Install it, or add machines from your SSH config."
            }
            Problem::NotRunning => "Tailscale isn't running on this computer. Open Tailscale and try again.",
            Problem::LoggedOut => {
                "Tailscale is logged out or waiting for approval. Sign in to Tailscale and try again."
            }
            Problem::Stopped => "Tailscale is turned off on this computer. Connect Tailscale and try again.",
            Problem::Unreadable => "Could not read tailscale status. Check Tailscale and try again.",
        }
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for Problem {}

fn executable(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The first `tailscale` on `path`, then the first executable fallback.
pub(crate) fn locate(path: Option<&OsStr>, fallbacks: &[PathBuf]) -> Option<PathBuf> {
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("tailscale"))
        .chain(fallbacks.iter().cloned())
        .find(|candidate| executable(candidate))
}

/// The documented locations, or XT_TAILSCALE_FALLBACKS (colon-separated,
/// empty for none) so that tests never reach a real installation.
fn fallbacks() -> Vec<PathBuf> {
    match std::env::var_os("XT_TAILSCALE_FALLBACKS") {
        Some(list) => std::env::split_paths(&list).filter(|p| p.is_absolute()).collect(),
        None => FALLBACKS.iter().map(PathBuf::from).collect(),
    }
}

/// `tailscale status --json`, within five seconds and 8 MiB.
pub(crate) fn status_json() -> Result<Vec<u8>, Problem> {
    let cli = locate(std::env::var_os("PATH").as_deref(), &fallbacks()).ok_or(Problem::Missing)?;
    let out = crate::proc::output_limited(
        Command::new(cli).args(["status", "--json"]),
        None,
        Some(Instant::now() + Duration::from_secs(5)),
        true,
        8 * 1024 * 1024,
    )
    .map_err(|_| Problem::Unreadable)?;
    // The CLI exits non-zero when it cannot reach tailscaled at all.
    if !out.status.success() {
        return Err(Problem::NotRunning);
    }
    Ok(out.stdout)
}

// Field names from tailscale.com/ipn/ipnstate (Status and PeerStatus).
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    backend_state: Option<String>,
    peer: Option<BTreeMap<String, Peer>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Peer {
    host_name: Option<String>,
    #[serde(rename = "DNSName")]
    dns_name: Option<String>,
    #[serde(rename = "OS")]
    os: Option<String>,
    online: Option<bool>,
    last_seen: Option<String>,
    tags: Option<Vec<String>>,
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Option<Vec<String>>,
    /// Set when someone shared this device in from another tailnet.
    #[serde(rename = "AltSharerUserID")]
    alt_sharer_user_id: Option<u64>,
    /// A device of someone the member shared to. `tailscale status` hides these.
    sharee_node: Option<bool>,
    /// Present only when the device runs Tailscale SSH.
    #[serde(rename = "sshHostKeys")]
    ssh_host_keys: Option<Vec<String>>,
}

/// One device on the tailnet, with the reason it is skipped, if any.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct Device {
    /// The first label of its MagicDNS name: unique on the tailnet.
    pub(crate) device: String,
    /// Its full MagicDNS name, the SSH destination.
    pub(crate) host: String,
    pub(crate) hostname: String,
    /// linux or macos for the devices Crosstown can use, else as Tailscale says.
    pub(crate) os: String,
    pub(crate) online: bool,
    pub(crate) last_seen: Option<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) tailscale_ssh: bool,
    pub(crate) shared: bool,
    /// offline, unsupported_os or shared.
    pub(crate) skip: Option<&'static str>,
    #[serde(skip)]
    pub(crate) host_keys: Vec<String>,
    #[serde(skip)]
    pub(crate) addresses: Vec<String>,
}

fn dns_host(name: &str) -> Option<(String, String)> {
    let host = name.strip_suffix('.').unwrap_or(name);
    let (first, _) = host.split_once('.')?;
    (super::literal(first)
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty() && label.len() <= 63 && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }))
    .then(|| (first.to_ascii_lowercase(), host.to_ascii_lowercase()))
}

fn check_state(state: Option<&str>) -> Result<(), Problem> {
    match state {
        Some("Running") => Ok(()),
        Some("NeedsLogin" | "NeedsMachineAuth") => Err(Problem::LoggedOut),
        Some("Stopped") => Err(Problem::Stopped),
        Some("NoState" | "Starting") => Err(Problem::NotRunning),
        _ => Err(Problem::Unreadable),
    }
}

/// Every peer with a usable MagicDNS name, eligible ones first, then by name.
/// Self is not a peer. Devices of people the member shared to are left out.
pub(crate) fn parse(bytes: &[u8], include_shared: bool) -> Result<Vec<Device>, Problem> {
    let status: Status = serde_json::from_slice(bytes).map_err(|_| Problem::Unreadable)?;
    check_state(status.backend_state.as_deref())?;
    let mut devices = Vec::new();
    for peer in status.peer.unwrap_or_default().into_values() {
        if peer.sharee_node == Some(true) {
            continue;
        }
        let Some((device, host)) = peer.dns_name.as_deref().and_then(dns_host) else { continue };
        let os = match peer.os.as_deref().unwrap_or_default() {
            "linux" => "linux".to_owned(),
            "macOS" => "macos".to_owned(),
            other => other.chars().filter(|c| c.is_ascii_alphanumeric()).take(32).collect(),
        };
        let online = peer.online == Some(true);
        let shared = peer.alt_sharer_user_id.is_some_and(|id| id != 0);
        let skip = if shared && !include_shared {
            Some("shared")
        } else if !matches!(os.as_str(), "linux" | "macos") {
            Some("unsupported_os")
        } else if !online {
            Some("offline")
        } else {
            None
        };
        // Tailscale writes the zero time when it has no answer.
        let last_seen = peer
            .last_seen
            .filter(|t| !t.starts_with("0001-") && t.len() <= 64 && t.bytes().all(|b| b.is_ascii_graphic()));
        let tags = peer
            .tags
            .unwrap_or_default()
            .into_iter()
            .filter(|t| t.len() <= 128 && t.strip_prefix("tag:").is_some_and(super::connections::segment))
            .collect();
        let host_keys: Vec<String> = peer
            .ssh_host_keys
            .unwrap_or_default()
            .iter()
            .map(|k| k.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
            .filter(|k| crate::kind::ssh::host_key_fingerprint(k).is_ok())
            .take(16)
            .collect();
        let hostname = peer.host_name.unwrap_or_default().chars().filter(|c| !c.is_control()).take(64).collect();
        devices.push(Device {
            device,
            host,
            hostname,
            os,
            online,
            last_seen,
            tags,
            tailscale_ssh: !host_keys.is_empty(),
            shared,
            skip,
            host_keys,
            addresses: peer.tailscale_ips.unwrap_or_default(),
        });
    }
    devices.sort_by(|a, b| (a.skip.is_some(), &a.device, &a.host).cmp(&(b.skip.is_some(), &b.device, &b.host)));
    Ok(devices)
}

/// The tailnet as the local daemon sees it now.
pub(crate) fn read(include_shared: bool) -> Result<Vec<Device>, Problem> {
    parse(&status_json()?, include_shared)
}

/// Literal MagicDNS names for the older one-at-a-time lists. The short
/// name must be unambiguous.
pub(crate) fn names() -> Result<BTreeMap<String, String>> {
    let bytes = status_json()?;
    let status: serde_json::Value = serde_json::from_slice(&bytes)?;
    let mut found = BTreeMap::new();
    for peer in status["Peer"].as_object().context("tailscale status has no Peer table")?.values() {
        let Some(dns) = peer["DNSName"].as_str() else { continue };
        let host = dns.strip_suffix('.').unwrap_or(dns);
        let Some((name, _)) = host.split_once('.') else { continue };
        if super::literal(name)
            && host
                .split('.')
                .all(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        {
            anyhow::ensure!(found.insert(name.to_owned(), host.to_owned()).is_none(), "ambiguous tailnet name {name}");
        }
    }
    Ok(found)
}

/// How long the workspace keeps one reading of the tailnet.
pub(crate) const WATCH_PERIOD: Duration = Duration::from_secs(300);

struct Reading {
    at: Instant,
    devices: Option<Vec<Device>>,
}

static WATCH: std::sync::Mutex<(Option<Reading>, bool)> = std::sync::Mutex::new((None, false));

/// The eligible devices from the last reading, read again in the background
/// once it is older than WATCH_PERIOD. Only the first reading waits. This
/// runs `tailscale status` and nothing else: never SSH.
pub(crate) fn watched() -> Option<Vec<Device>> {
    let mut guard = WATCH.lock().ok()?;
    let fresh = guard.0.as_ref().is_some_and(|r| r.at.elapsed() < WATCH_PERIOD);
    if guard.0.is_none() {
        // Callers that arrive during the first read wait for it rather than
        // run their own. Later reads happen in the background.
        let devices = read(false).ok();
        guard.0 = Some(Reading { at: Instant::now(), devices: devices.clone() });
        return devices;
    }
    if !fresh && !guard.1 {
        guard.1 = true;
        std::thread::spawn(|| {
            let devices = read(false).ok();
            if let Ok(mut guard) = WATCH.lock() {
                *guard = (Some(Reading { at: Instant::now(), devices }), false);
            }
        });
    }
    guard.0.as_ref().and_then(|r| r.devices.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Vec<u8> {
        use russh::keys::{PrivateKey, ssh_key::private::Ed25519Keypair};
        let key = PrivateKey::from(Ed25519Keypair::from_seed(&[3; 32])).public_key().to_openssh().unwrap();
        json!({
            "BackendState": "Running",
            "Self": {"DNSName": "here.tail.example.", "OS": "macOS", "Online": true},
            "Peer": {
                "a": {"HostName": "Build Box", "DNSName": "build.tail.example.", "OS": "linux", "Online": true,
                      "Tags": ["tag:crosstown", "tag:gpu", "tag:bad name"], "sshHostKeys": [format!("{key} root@build"), "ssh-dss AAAA"],
                      "TailscaleIPs": ["100.64.0.1"], "LastSeen": "0001-01-01T00:00:00Z"},
                "b": {"HostName": "studio", "DNSName": "studio.tail.example.", "OS": "macOS", "Online": true, "Tags": null},
                "c": {"HostName": "phone", "DNSName": "phone.tail.example.", "OS": "iOS", "Online": true},
                "d": {"HostName": "nas", "DNSName": "nas.tail.example.", "OS": "linux", "Online": false,
                      "LastSeen": "2026-12-01T10:00:00Z"},
                "e": {"HostName": "guest", "DNSName": "guest.other.example.", "OS": "linux", "Online": true, "AltSharerUserID": 7},
                "f": {"HostName": "sharee", "DNSName": "sharee.tail.example.", "OS": "linux", "Online": true, "ShareeNode": true},
                "g": {"HostName": "pc", "DNSName": "pc.tail.example.", "OS": "windows", "Online": true},
                "h": {"DNSName": "-bad.tail.example."}
            }
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn peers_are_filtered_with_reasons_and_keep_only_canonical_published_keys() {
        let devices = parse(&fixture(), false).unwrap();
        let rows: Vec<_> = devices.iter().map(|d| (d.device.as_str(), d.os.as_str(), d.skip)).collect();
        assert_eq!(
            rows,
            [
                ("build", "linux", None),
                ("studio", "macos", None),
                ("guest", "linux", Some("shared")),
                ("nas", "linux", Some("offline")),
                ("pc", "windows", Some("unsupported_os")),
                ("phone", "iOS", Some("unsupported_os")),
            ]
        );
        let build = &devices[0];
        assert_eq!(build.host, "build.tail.example");
        assert_eq!(build.hostname, "Build Box");
        assert_eq!(build.tags, ["tag:crosstown", "tag:gpu"]);
        assert!(build.tailscale_ssh);
        assert_eq!(build.host_keys.len(), 1);
        assert!(!build.host_keys[0].contains("root@"));
        assert_eq!(build.last_seen, None);
        assert_eq!(build.addresses, ["100.64.0.1"]);
        assert!(!devices[1].tailscale_ssh);
        assert_eq!(devices[3].last_seen.as_deref(), Some("2026-12-01T10:00:00Z"));
        let shared = parse(&fixture(), true).unwrap();
        assert_eq!(shared.iter().find(|d| d.device == "guest").unwrap().skip, None);
        assert!(shared.iter().find(|d| d.device == "guest").unwrap().shared);
    }

    #[test]
    fn backend_states_name_the_problem() {
        for (state, problem) in [
            ("NeedsLogin", Problem::LoggedOut),
            ("NeedsMachineAuth", Problem::LoggedOut),
            ("Stopped", Problem::Stopped),
            ("Starting", Problem::NotRunning),
            ("Other", Problem::Unreadable),
        ] {
            let body = json!({"BackendState": state, "Peer": null}).to_string();
            assert_eq!(parse(body.as_bytes(), false), Err(problem));
        }
        assert_eq!(parse(b"not json", false), Err(Problem::Unreadable));
        assert_eq!(parse(br#"{"BackendState":"Running","Peer":null}"#, false), Ok(vec![]));
    }

    #[test]
    fn the_cli_is_found_on_path_before_documented_locations() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, app) = (dir.path().join("bin"), dir.path().join("Tailscale.app/Contents/MacOS"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        let bundle = app.join("Tailscale");
        std::fs::write(&bundle, "#!/bin/sh\n").unwrap();
        let fallbacks = [dir.path().join("missing"), bundle.clone()];
        let path = std::env::join_paths([&bin]).unwrap();
        assert_eq!(locate(Some(&path), &fallbacks), None, "a file must be executable");
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(locate(Some(&path), &fallbacks), Some(bundle.clone()));
        let cli = bin.join("tailscale");
        std::fs::write(&cli, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(locate(Some(&path), &fallbacks), Some(cli));
        assert_eq!(locate(Some(OsStr::new("relative")), &[]), None);
        assert_eq!(locate(None, std::slice::from_ref(&bundle)), Some(bundle));
    }
}
