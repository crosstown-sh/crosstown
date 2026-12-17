//! Find machines on a tailnet or in ~/.ssh/config, check them and add the
//! chosen ones. Every test uses fixtures: a fake `tailscale`, a fake `ssh`
//! and, in the ignored test, OpenSSH against a loopback server.
mod common;

use russh::keys::{PrivateKey, ssh_key::private::Ed25519Keypair};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

fn key(seed: u8) -> PrivateKey {
    Ed25519Keypair::from_seed(&[seed; 32]).into()
}
fn public(seed: u8) -> String {
    key(seed).public_key().to_openssh().unwrap()
}

fn executable(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

// Answers like `tailscale status --json` from $HOME/status.json, or fails like
// a CLI that cannot reach tailscaled when that file is missing.
const TAILSCALE: &str = r#"#!/bin/sh
test "$*" = "status --json" || exit 2
echo "$0" >> "$HOME/tailscale-calls"
test -f "$HOME/status.json" || { echo 'failed to connect to local tailscaled' >&2; exit 1; }
exec /bin/cat "$HOME/status.json"
"#;

// Records each call, then answers as the host named after `--` would, from
// $HOME/hosts/HOST: reachable, refused, slow or wrong-key. A pinned call
// fails unless the host's presented key is in the pinned file, as OpenSSH
// does with StrictHostKeyChecking.
const SSH: &str = r#"#!/bin/bash
mkdir -p "$HOME/running"
touch "$HOME/running/$$"
ls "$HOME/running" | wc -l >> "$HOME/concurrency"
trap 'rm -f "$HOME/running/$$"' EXIT
pins=""
host=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) case "$2" in UserKnownHostsFile=*) pins="${2#UserKnownHostsFile=}" ;; esac; shift 2 ;;
    --) host="$2"; break ;;
    *) shift ;;
  esac
done
echo "$host ${pins:+pinned}" >> "$HOME/ssh-calls"
[ -n "$pins" ] && cp "$pins" "$HOME/pinned-$host"
mode=$(cat "$HOME/hosts/$host" 2>/dev/null || echo unreachable)
presented="$HOME/presented/$host"
if [ -n "$pins" ] && [ -f "$presented" ] && ! grep -qF "$(cat "$presented")" "$pins"; then
  echo '@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@' >&2
  echo 'Host key verification failed.' >&2
  exit 255
fi
case "$mode" in
  linux) sleep "${SSH_DELAY:-0}"; printf 'Linux x86_64\n16\nMemTotal:       33554432 kB\n/home/ci\n' ;;
  macos) printf 'Darwin arm64\n10\n34359738368\n/Users/me\n' ;;
  refused) echo "ci@$host: Permission denied (publickey)." >&2; exit 255 ;;
  slow) sleep 30 ;;
  unknown) echo "No ED25519 host key is known for $host and you have requested strict checking." >&2
           echo 'Host key verification failed.' >&2; exit 255 ;;
  changed) echo '@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@' >&2
           echo 'Host key verification failed.' >&2; exit 255 ;;
  freebsd) printf 'FreeBSD amd64\n4\n0\n/home/x\n' ;;
  *) echo "ssh: connect to host $host port 22: Connection refused" >&2; exit 255 ;;
esac
"#;

struct Net {
    _dir: tempfile::TempDir,
    home: PathBuf,
}

fn peer(name: &str, os: &str) -> Value {
    json!({"HostName":name,"DNSName":format!("{}.tail.example.",name.to_lowercase()),"OS":os,"Online":true,
        "TailscaleIPs":[format!("100.64.{}.{}", name.len(), name.as_bytes()[0])]})
}

impl Net {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        executable(&home.join("bin/tailscale"), TAILSCALE);
        executable(&home.join("bin/ssh"), SSH);
        let net = Net { _dir: dir, home };
        let mut build = peer("Build", "linux");
        build["Tags"] = json!(["tag:crosstown", "tag:gpu", "tag:os"]);
        build["sshHostKeys"] = json!([public(1)]);
        let mut studio = peer("Studio", "macOS");
        studio["Tags"] = json!(["tag:ci"]);
        let mut nas = peer("nas", "linux");
        nas["Online"] = json!(false);
        nas["LastSeen"] = json!("2026-12-01T10:00:00Z");
        let mut guest = peer("guest", "linux");
        guest["AltSharerUserID"] = json!(42);
        let mut locked = peer("locked", "linux");
        locked["Tags"] = json!(["tag:crosstown"]);
        net.status(json!({"BackendState":"Running",
            "Self":{"HostName":"here","DNSName":"here.tail.example.","OS":"macOS","Online":true},
            "Peer":{"k1":build,"k2":studio,"k3":peer("phone","iOS"),"k4":nas,"k5":guest,"k6":locked,
                    "k7":peer("tv","tvOS"),"k8":peer("pc","windows"),"k9":peer("droid","android")}}));
        for (host, mode) in [("build", "linux"), ("studio", "macos"), ("locked", "refused"), ("guest", "linux")] {
            net.host(host, mode);
        }
        net
    }
    fn status(&self, value: Value) {
        fs::write(self.home.join("status.json"), value.to_string()).unwrap();
    }
    fn host(&self, name: &str, mode: &str) {
        fs::create_dir_all(self.home.join("hosts")).unwrap();
        fs::write(self.home.join("hosts").join(format!("{name}.tail.example")), mode).unwrap();
    }
    fn xt(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xt"));
        cmd.args(args)
            .current_dir(&self.home)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", format!("{}:/usr/bin:/bin", self.home.join("bin").display()))
            .env("XT_CONFIG", self.home.join("cfg/targets.toml"))
            .env("XT_STATE_DIR", self.home.join("state"))
            .env("XT_TAILSCALE_FALLBACKS", "");
        cmd
    }
    fn json(&self, args: &[&str]) -> Value {
        let out = self.xt(args).arg("--json").output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn fails(&self, args: &[&str]) -> String {
        let out = self.xt(args).output().unwrap();
        assert!(!out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!err.contains("panicked"), "{err}");
        err
    }
    fn config(&self) -> Option<String> {
        fs::read_to_string(self.home.join("cfg/targets.toml")).ok()
    }
    fn calls(&self) -> String {
        fs::read_to_string(self.home.join("ssh-calls")).unwrap_or_default()
    }
}

fn machine<'a>(list: &'a Value, device: &str) -> &'a Value {
    list["machines"].as_array().unwrap().iter().find(|m| m["device"] == device).unwrap()
}

#[test]
fn the_tailnet_lists_eligible_machines_checks_them_and_explains_the_rest() {
    let net = Net::new();
    let list = net.json(&["discover", "tailscale", "--all"]);
    assert_eq!(list["source"], "tailnet");
    assert_eq!(list["select_tag"], "tag:crosstown");
    assert_eq!((list["found"].as_u64(), list["new"].as_u64()), (Some(3), Some(3)));
    let devices: Vec<_> = list["machines"].as_array().unwrap().iter().map(|m| m["device"].as_str().unwrap()).collect();
    assert_eq!(devices, ["build", "locked", "studio", "droid", "guest", "nas", "pc", "phone", "tv"]);
    assert!(!devices.contains(&"here"), "Self is never a candidate");
    for (device, reason) in [
        ("guest", "shared"),
        ("nas", "offline"),
        ("phone", "unsupported_os"),
        ("pc", "unsupported_os"),
        ("tv", "unsupported_os"),
        ("droid", "unsupported_os"),
    ] {
        let m = machine(&list, device);
        assert_eq!(m["skip"], reason, "{device}");
        assert!(m["check"].is_null() && m["suggested"].is_null(), "{device}");
    }
    assert_eq!(machine(&list, "nas")["last_seen"], "2026-12-01T10:00:00Z");
    assert_eq!(machine(&list, "tv")["os"], "tvOS");
    let build = machine(&list, "build");
    assert_eq!(build["host"], "build.tail.example");
    assert_eq!(build["tailscale_ssh"], true);
    assert_eq!(build["tags"], json!(["tag:crosstown", "tag:gpu", "tag:os"]));
    assert_eq!(
        build["check"],
        json!({"status":"reachable","platform":"linux-x64","cpus":16,"memory_bytes":34359738368_u64,"worker":build["check"]["worker"]})
    );
    assert_eq!(
        build["suggested"],
        json!({"name":"build","slots":4,"tags":["crosstown","gpu"],"selected":true,
            "work_dir":"/home/ci/.local/share/crosstown/work"})
    );
    let studio = machine(&list, "studio");
    assert_eq!(studio["tailscale_ssh"], false);
    assert_eq!(studio["check"]["platform"], "macos-arm64");
    assert_eq!(studio["suggested"]["slots"], 2);
    assert_eq!(studio["suggested"]["selected"], false, "only tag:crosstown starts selected");
    let locked = machine(&list, "locked");
    assert_eq!(locked["check"], json!({"status":"auth_refused"}));
    assert_eq!(locked["suggested"]["selected"], false, "a machine that failed its check is never selected");
    assert!(locked["suggested"]["slots"].is_null());
    // Only eligible machines were checked, and only the one that publishes keys was pinned.
    let mut calls: Vec<_> = net.calls().lines().map(str::to_owned).collect();
    calls.sort();
    assert_eq!(calls, ["build.tail.example pinned", "locked.tail.example ", "studio.tail.example "]);
    assert_eq!(
        fs::read_to_string(net.home.join("pinned-build.tail.example")).unwrap().trim(),
        format!("build.tail.example {}", public(1))
    );
    // Another tag selects other machines; shared devices join only on request.
    let tagged = net.json(&["discover", "tailscale", "--all", "--select-tag", "tag:ci"]);
    assert_eq!(machine(&tagged, "studio")["suggested"]["selected"], true);
    assert_eq!(machine(&tagged, "build")["suggested"]["selected"], false);
    let shared = net.json(&["discover", "tailscale", "--all", "--include-shared"]);
    assert_eq!(machine(&shared, "guest")["skip"], Value::Null);
    assert_eq!(machine(&shared, "guest")["shared"], true);
    for bad in ["crosstown", "tag:", "tag:a b"] {
        net.fails(&["discover", "tailscale", "--all", "--select-tag", bad]);
    }
    let text = String::from_utf8(net.xt(&["discover", "tailscale", "--all"]).output().unwrap().stdout).unwrap();
    for line in [
        "Found 3 machines on your tailnet, 3 new.",
        "[x] build  build.tail.example  reachable",
        "linux-x64 · 16 cores · 32 GiB · Tailscale SSH",
        "as build · 4 slots · tags crosstown, gpu",
        "[ ] locked  locked.tail.example  auth refused",
        "- phone  skipped: unsupported os (iOS)",
        "Preview the selected machines with xt discover tailscale --all --add build",
    ] {
        assert!(text.contains(line), "{line}\n{text}");
    }
    assert!(net.config().is_none(), "listing never writes");
}

#[test]
fn each_failed_check_is_named_and_no_check_outlasts_its_limit() {
    let net = Net::new();
    net.host("studio", "slow");
    net.host("build", "unknown");
    net.host("locked", "freebsd");
    let start = std::time::Instant::now();
    let list = net.json(&["discover", "tailscale", "--all"]);
    assert!(start.elapsed() < std::time::Duration::from_secs(20), "{:?}", start.elapsed());
    assert_eq!(machine(&list, "studio")["check"]["status"], "timed_out");
    assert_eq!(machine(&list, "build")["check"]["status"], "host_key_mismatch", "a pinned host never falls back");
    assert_eq!(machine(&list, "locked")["check"], json!({"status":"unsupported","platform":"freebsd-amd64"}));
    // Unpinned, the same answer is an unknown key; a changed key is named as such.
    net.status(json!({"BackendState":"Running","Peer":{"a":peer("Build","linux")}}));
    let list = net.json(&["discover", "tailscale", "--all"]);
    assert_eq!(machine(&list, "build")["check"]["status"], "host_key_unknown");
    net.host("build", "changed");
    assert_eq!(machine(&net.json(&["discover", "tailscale", "--all"]), "build")["check"]["status"], "host_key_changed");
    net.host("build", "gone");
    assert_eq!(machine(&net.json(&["discover", "tailscale", "--all"]), "build")["check"]["status"], "unreachable");
}

#[test]
fn a_published_host_key_is_the_only_one_accepted() {
    let net = Net::new();
    fs::create_dir_all(net.home.join("presented")).unwrap();
    fs::write(net.home.join("presented/build.tail.example"), public(2)).unwrap();
    let list = net.json(&["discover", "tailscale", "--all"]);
    assert_eq!(machine(&list, "build")["check"]["status"], "host_key_mismatch");
    assert_eq!(machine(&list, "build")["suggested"]["selected"], false);
    let err = net.fails(&["discover", "tailscale", "--all", "--add", "build"]);
    assert!(err.contains("host key mismatch") && err.contains("did not publish"), "{err}");
    let err = net.fails(&["discover", "tailscale", "--inspect", "build.tail.example"]);
    assert!(err.contains("did not publish"), "{err}");
    fs::write(net.home.join("presented/build.tail.example"), public(1)).unwrap();
    let inspected = net.json(&["discover", "tailscale", "--inspect", "build.tail.example"]);
    assert_eq!(inspected["items"][0]["fields"]["platform"], "linux-x64");
    assert!(net.config().is_none());
}

#[test]
fn checks_run_in_parallel_up_to_eight_at_a_time() {
    let net = Net::new();
    let mut peers = serde_json::Map::new();
    for n in 0..12 {
        let name = format!("node{n:02}");
        net.host(&name, "linux");
        peers.insert(name.clone(), peer(&name, "linux"));
    }
    net.status(json!({"BackendState":"Running","Peer":peers}));
    let out = net.xt(&["discover", "tailscale", "--all", "--json"]).env("SSH_DELAY", "0.6").output().unwrap();
    assert!(out.status.success());
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(list["machines"].as_array().unwrap().iter().all(|m| m["check"]["status"] == "reachable"));
    let seen: Vec<u32> =
        fs::read_to_string(net.home.join("concurrency")).unwrap().lines().map(|l| l.trim().parse().unwrap()).collect();
    assert_eq!(seen.len(), 12);
    let peak = *seen.iter().max().unwrap();
    assert!((2..=8).contains(&peak), "peak {peak}");
}

#[test]
fn chosen_machines_are_previewed_then_added_with_unique_names_tags_and_pinned_keys() {
    let net = Net::new();
    fs::create_dir_all(net.home.join("cfg")).unwrap();
    fs::write(
        net.home.join("cfg/targets.toml"),
        "[targets.build]\nkind = \"local\"\n\n[targets.old]\nkind = \"ssh\"\nhost = \"me@studio.tail.example\"\nwork_dir = \"/srv/xt\"\n",
    )
    .unwrap();
    let before = net.config().unwrap();
    let list = net.json(&["discover", "tailscale", "--all"]);
    assert_eq!(list["new"], 2);
    assert_eq!(machine(&list, "studio")["configured"], "old");
    assert!(machine(&list, "studio")["check"].is_null(), "an added machine is not checked again");
    assert_eq!(machine(&list, "build")["suggested"]["name"], "build-2");
    assert!(net.fails(&["discover", "tailscale", "--all", "--add", "studio"]).contains("already the target old"));
    assert!(net.fails(&["discover", "tailscale", "--all", "--add", "locked"]).contains("auth refused"));
    assert!(net.fails(&["discover", "tailscale", "--all", "--add", "phone"]).contains("skipped"));
    assert!(net.fails(&["discover", "tailscale", "--all", "--add", "nobody"]).contains("not listed"));
    net.fails(&["discover", "tailscale", "--add", "build"]);
    net.fails(&["discover", "tailscale", "--all", "--apply"]);
    let preview = net.json(&["discover", "tailscale", "--all", "--add", "build"]);
    assert_eq!(preview["written"], false);
    assert_eq!(net.config().unwrap(), before);
    let row = &preview["targets"][0];
    assert_eq!(
        (row["name"].as_str(), row["slots"].as_u64(), row["auto"].as_bool()),
        (Some("build-2"), Some(4), Some(false))
    );
    assert_eq!(row["host_keys"].as_array().unwrap().len(), 1);
    assert!(row["host_keys"][0].as_str().unwrap().starts_with("SHA256:"));
    let saved = net.json(&["discover", "tailscale", "--all", "--add", "build", "--apply", "--auto"]);
    assert_eq!(saved["written"], true);
    let text = net.config().unwrap();
    assert!(text.starts_with(&before), "existing entries stay byte for byte");
    let cfg: toml::Table = toml::from_str(&text).unwrap();
    let t = &cfg["targets"]["build-2"];
    assert_eq!(t["host"].as_str(), Some("build.tail.example"));
    assert_eq!(t["catalog"].as_str(), Some("tailscale"));
    assert_eq!(t["os"].as_str(), Some("linux"));
    assert_eq!(t["arch"].as_str(), Some("x64"));
    assert_eq!(t["auto"].as_bool(), Some(true));
    assert_eq!(t["work_dir"].as_str(), Some("/home/ci/.local/share/crosstown/work"));
    assert_eq!(
        t["tags"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect::<Vec<_>>(),
        ["crosstown", "gpu"]
    );
    assert_eq!(t["host_keys"].as_array().unwrap()[0].as_str(), Some(public(1).as_str()));
    let again = net.json(&["discover", "tailscale", "--all"]);
    assert_eq!((again["found"].as_u64(), again["new"].as_u64()), (Some(3), Some(1)));
    assert_eq!(machine(&again, "build")["configured"], "build-2");
    // The member can choose one directory, and edit the connection later without losing the pins.
    let mut peers = json!({"a":peer("Other","linux")});
    peers["b"] = json!({"HostName":"Build","DNSName":"build.tail.example.","OS":"linux","Online":true,"sshHostKeys":[public(1)]});
    net.status(json!({"BackendState":"Running","Peer":peers}));
    net.host("other", "linux");
    let other = net.json(&["discover", "tailscale", "--all", "--add", "Other.tail.example", "--work-dir", "/srv/x"]);
    assert_eq!(other["targets"][0]["work_dir"], "/srv/x");
    assert_eq!(other["targets"][0]["name"], "other");
    let edited = net.json(&["edit-connection", "build-2", "--set", "slots=2", "--apply"]);
    assert_eq!(edited["written"], true);
    let cfg: toml::Table = toml::from_str(&net.config().unwrap()).unwrap();
    assert_eq!(cfg["targets"]["build-2"]["slots"].as_integer(), Some(2));
    assert_eq!(cfg["targets"]["build-2"]["host_keys"].as_array().unwrap().len(), 1);
}

#[test]
fn ssh_config_hosts_get_the_same_checks_and_checklist() {
    let net = Net::new();
    fs::create_dir_all(net.home.join(".ssh")).unwrap();
    fs::write(net.home.join(".ssh/config"), "Host lab mac\nHost * !skip\n").unwrap();
    net.host("lab", "linux");
    net.host("mac", "macos");
    fs::rename(net.home.join("hosts/lab.tail.example"), net.home.join("hosts/lab")).unwrap();
    fs::rename(net.home.join("hosts/mac.tail.example"), net.home.join("hosts/mac")).unwrap();
    let list = net.json(&["discover", "ssh", "--all"]);
    assert_eq!(list["source"], "aliases");
    assert_eq!((list["found"].as_u64(), list["new"].as_u64()), (Some(2), Some(2)));
    assert_eq!(machine(&list, "lab")["check"]["platform"], "linux-x64");
    assert_eq!(machine(&list, "mac")["suggested"]["slots"], 2);
    assert!(list["machines"].as_array().unwrap().iter().all(|m| m["suggested"]["selected"] == false));
    assert!(!net.calls().contains("pinned"));
    net.json(&["discover", "ssh", "--all", "--add", "lab", "mac", "--apply"]);
    let cfg: toml::Table = toml::from_str(&net.config().unwrap()).unwrap();
    assert_eq!(cfg["targets"]["lab"]["catalog"].as_str(), Some("ssh"));
    assert_eq!(cfg["targets"]["mac"]["os"].as_str(), Some("macos"));
    assert!(cfg["targets"]["lab"].get("host_keys").is_none());
    assert!(fs::read_to_string(net.home.join("tailscale-calls")).is_err(), "ssh never reads the tailnet");
}

#[test]
fn tailscale_is_found_in_the_app_bundle_and_each_problem_is_named() {
    let net = Net::new();
    fs::remove_file(net.home.join("bin/tailscale")).unwrap();
    let err = net.fails(&["discover", "tailscale", "--all"]);
    assert!(err.contains("Tailscale isn't installed"), "{err}");
    let bundle = net.home.join("Applications/Tailscale.app/Contents/MacOS/Tailscale");
    executable(&bundle, TAILSCALE);
    let fallbacks = format!("{}:{}", net.home.join("missing").display(), bundle.display());
    let run = |args: &[&str]| net.xt(args).env("XT_TAILSCALE_FALLBACKS", &fallbacks).output().unwrap();
    let out = run(&["discover", "tailscale", "--all", "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read_to_string(net.home.join("tailscale-calls")).unwrap().trim(), bundle.display().to_string());
    for (status, message) in [
        (json!({"BackendState":"NeedsLogin"}), "logged out"),
        (json!({"BackendState":"Stopped"}), "turned off"),
        (json!({"BackendState":"Starting"}), "isn't running"),
    ] {
        net.status(status);
        let err = String::from_utf8(run(&["discover", "tailscale", "--all"]).stderr).unwrap();
        assert!(err.contains(message), "{err}");
    }
    fs::remove_file(net.home.join("status.json")).unwrap();
    let err = String::from_utf8(run(&["discover", "tailscale", "--all"]).stderr).unwrap();
    assert!(err.contains("isn't running"), "{err}");
    // PATH comes first.
    executable(&net.home.join("bin/tailscale"), TAILSCALE);
    net.status(json!({"BackendState":"Running","Peer":{}}));
    assert!(run(&["discover", "tailscale", "--all"]).status.success());
    assert!(fs::read_to_string(net.home.join("tailscale-calls")).unwrap().trim_end().ends_with("bin/tailscale"));
}

#[test]
fn an_agent_cannot_discover_or_add_machines() {
    let net = Net::new();
    for args in [
        &["discover", "tailscale", "--all"][..],
        &["discover", "tailscale", "--all", "--add", "build", "--apply"],
        &["discover", "ssh", "--all"],
    ] {
        let out = net.xt(args).env("XT_KEY", "agent-key").output().unwrap();
        assert!(!out.status.success());
    }
    assert!(net.calls().is_empty());
    assert!(fs::read_to_string(net.home.join("tailscale-calls")).is_err());
    assert!(net.config().is_none());
}

#[test]
fn a_target_with_host_keys_connects_with_only_those_keys() {
    let w = common::World::new("");
    let recorder = w.root.join("record-ssh");
    let pinned = w.root.join("pinned");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-ssh");
    fs::write(
        &recorder,
        format!(
            "for a; do case \"$a\" in UserKnownHostsFile=*) cp \"${{a#UserKnownHostsFile=}}\" '{}'; break ;; esac; done\n\
             printf '%s\\n' \"$@\" > '{}'\nexec '{}' \"$@\"\n",
            pinned.display(),
            w.root.join("args").display(),
            fake.display()
        ),
    )
    .unwrap();
    let cfg = fs::read_to_string(&w.config).unwrap();
    let cfg = cfg
        .lines()
        .map(|l| {
            if l.starts_with("ssh =") {
                format!(
                    "ssh = [\"bash\", \"{}\"]\nhost_keys = [\"{}\"]\nssh_options = [\"-o\", \"UserKnownHostsFile=/dev/null\"]",
                    recorder.display(),
                    public(4)
                )
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&w.config, &cfg).unwrap();
    let out = w.xt(&["run", "-t", "box", "--", "echo pinned"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "pinned");
    let args = fs::read_to_string(w.root.join("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    let first = |prefix: &str| args.iter().find(|a| a.starts_with(prefix)).copied().unwrap();
    // OpenSSH keeps the first value: the pins come before the target's own options.
    assert!(first("UserKnownHostsFile=").contains("xt-pins-"));
    assert_eq!(first("HostKeyAlias="), "HostKeyAlias=box");
    assert_eq!(first("StrictHostKeyChecking="), "StrictHostKeyChecking=yes");
    assert_eq!(first("GlobalKnownHostsFile="), "GlobalKnownHostsFile=/dev/null");
    assert!(!args.contains(&"-F"), "the member's SSH config still applies");
    assert_eq!(fs::read_to_string(&pinned).unwrap(), format!("box {}\n", public(4)));
    // A bad key is a configuration error, before any connection.
    fs::write(&w.config, cfg.replace(&public(4), "ssh-ed25519 not-base64")).unwrap();
    let out = w.xt(&["run", "-t", "box", "--", "echo never"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("host_keys"));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires /usr/bin/ssh and a loopback port"]
async fn openssh_accepts_a_published_key_without_trust_on_first_use_and_refuses_another() -> anyhow::Result<()> {
    use russh::{
        Channel, ChannelId,
        server::{self, ChannelOpenHandle, Msg, Session},
    };
    use std::time::Duration;
    struct Host;
    impl server::Handler for Host {
        type Error = anyhow::Error;
        async fn auth_none(&mut self, user: &str) -> anyhow::Result<server::Auth> {
            anyhow::ensure!(user == "fixture");
            Ok(server::Auth::Accept)
        }
        async fn channel_open_session(
            &mut self,
            _: Channel<Msg>,
            reply: ChannelOpenHandle,
            _: &mut Session,
        ) -> anyhow::Result<()> {
            reply.accept().await;
            Ok(())
        }
        async fn exec_request(&mut self, id: ChannelId, data: &[u8], session: &mut Session) -> anyhow::Result<()> {
            anyhow::ensure!(data.starts_with(b"uname -sm;"));
            session.channel_success(id)?;
            session.data(id, b"Linux aarch64\n8\nMemTotal: 16777216 kB\n/home/fixture\n".as_slice())?;
            session.exit_status_request(id, 0)?;
            session.eof(id)?;
            session.close(id)?;
            Ok(())
        }
    }
    let net = Net::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    fs::create_dir_all(net.home.join(".ssh"))?;
    // No known_hosts anywhere: only the tailnet's keys can let ssh in.
    fs::write(
        net.home.join(".ssh/config"),
        format!(
            "Host build.tail.example\n  HostName 127.0.0.1\n  Port {port}\n  User fixture\n  IdentityFile none\n  IdentityAgent none\n"
        ),
    )?;
    executable(&net.home.join("bin/ssh"), "#!/bin/sh\nexec /usr/bin/ssh -F \"$HOME/.ssh/config\" \"$@\"\n");
    net.status(json!({"BackendState":"Running","Peer":{"a":{"HostName":"build","DNSName":"build.tail.example.",
        "OS":"linux","Online":true,"sshHostKeys":[public(1)]}}}));
    for (served, expected) in [(1, "reachable"), (2, "host_key_mismatch")] {
        let config = std::sync::Arc::new(server::Config { keys: vec![key(served)], ..Default::default() });
        let mut cmd = net.xt(&["discover", "tailscale", "--all", "--json"]);
        cmd.env_remove("SSH_AUTH_SOCK");
        let client = tokio::task::spawn_blocking(move || cmd.output());
        let (stream, _) = tokio::time::timeout(Duration::from_secs(12), listener.accept()).await??;
        let session = server::run_stream(config, stream, Host).await?;
        let out = client.await??;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let list: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(machine(&list, "build")["check"]["status"], expected);
        if served == 1 {
            assert_eq!(machine(&list, "build")["check"]["platform"], "linux-arm64");
        }
        drop(session);
    }
    assert!(!net.home.join(".ssh/known_hosts").exists());
    Ok(())
}
