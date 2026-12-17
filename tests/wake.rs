mod common;

use common::{World, text, wait_until};
use serde_json::Value;
use std::{
    fs,
    net::UdpSocket,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Output, Stdio},
    time::Duration,
};

const MAC: &str = "02:11:22:33:44:55";

struct Lan {
    w: World,
    receiver: UdpSocket,
}

impl Lan {
    fn new(relay: bool, wait: u32) -> Self {
        let w = World::new("[groups]\npool=['here','box']\n");
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = format!("mac='{MAC}',broadcast='127.0.0.1',port={}", receiver.local_addr().unwrap().port());
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-ssh");
        let ssh = w.root.join("sleeping");
        fs::write(
            &ssh,
            format!(
                r#"#!/bin/bash
if [[ -e '{0}/stall' ]]; then
    touch '{0}/probing'
    exec sleep 30
fi
if [[ ! -e '{0}/awake' ]]; then
    if [[ -e '{0}/denied' ]]; then echo 'Permission denied (publickey)' >&2
    else echo 'ssh: connect to host box: Connection timed out' >&2
    fi
    exit 255
fi
exec '{1}' "$@"
"#,
                w.root.display(),
                fake.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let via = if relay { "via='relay'" } else { &addr };
        let mut config = fs::read_to_string(&w.config)
            .unwrap()
            .replace(fake.to_str().unwrap(), ssh.to_str().unwrap())
            .replace("[targets.box]", &format!("[targets.box]\nwake={{ {via},wait='{wait}s' }}"));
        if relay {
            config = config.replace("[targets.box]", "[targets.box]\nworker_queue=true");
            fs::write(w.host.join("queue.toml"), "slots=1\n").unwrap();
            let worker = w.root.join("relay");
            fs::create_dir(&worker).unwrap();
            fs::write(worker.join("queue.toml"), format!("slots=1\n[wake]\nbox={{ {addr} }}")).unwrap();
            config.push_str(&format!("\n[targets.relay]\nkind='ssh'\nhost='relay'\nwork_dir='{}'\nssh=['{}']\nworker_queue=true\nauto=false\n",worker.display(),fake.display()));
        }
        fs::write(&w.config, config).unwrap();
        Self { w, receiver }
    }

    fn start(&self, args: &[&str]) -> Child {
        self.w.xt(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    }
    fn packet(&self) {
        self.receiver.set_read_timeout(Some(Duration::from_secs(12))).unwrap();
        let mut buf = [0; 256];
        let n = self.receiver.recv(&mut buf).unwrap();
        let mut expected = vec![255; 6];
        expected.extend([2, 17, 34, 51, 68, 85].repeat(16));
        assert_eq!(&buf[..n], expected);
    }
    fn none(&self) {
        self.receiver.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let e = self.receiver.recv(&mut [0; 256]).unwrap_err();
        assert!(matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock));
    }
    fn online(&self) {
        fs::write(self.w.root.join("awake"), "").unwrap();
    }
    fn placements(&self) -> Vec<Value> {
        fs::read_dir(self.w.state.join("runs"))
            .unwrap()
            .flatten()
            .filter_map(|e| serde_json::from_slice(&fs::read(e.path().join("placement.json")).ok()?).ok())
            .collect()
    }
}

fn completed(mut client: Child, code: i32) -> Output {
    wait_until("client completion", || client.try_wait().unwrap().is_some());
    let out = client.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
    out
}

#[test]
fn local_wake_needs_a_fresh_probe_and_includes_the_delay_in_startup() {
    let lan = Lan::new(false, 20);
    let mut child = lan.start(&["run", "-t", "pool", "--need", "cap:wake", "--", "echo only >> once; echo $XT_RUN"]);
    lan.packet();
    assert!(child.try_wait().unwrap().is_none());
    assert!(!lan.w.src(1).join("once").exists());
    lan.online();
    let out = completed(child, 0);
    let id = text(&out.stdout).trim().to_owned();
    assert!(text(&out.stderr).contains("wake packet sent"));
    assert_eq!(fs::read_to_string(lan.w.src(1).join("once")).unwrap(), "only\n");
    let placement = lan.placements().pop().unwrap();
    let wake = &placement["decision"]["wakes"]["box"];
    assert_eq!(wake["sent"], true, "{placement}");
    let ms = wake["ready_ms"].as_u64().unwrap();
    assert!(ms > 0);
    assert!(placement["summary"].as_str().unwrap().contains("after wake"));
    let dir = lan.w.state.join("runs").join(id);
    let run: Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
    let receipt: Value = serde_json::from_slice(&fs::read(dir.join("record.json")).unwrap()).unwrap();
    assert_eq!(receipt["record"]["placement"]["decision"]["wakes"]["box"], *wake);
    assert_eq!(receipt["record"]["startup_ms"], run["startup"]["millis"]);
    assert_eq!(run["wake_ms"], ms);
    assert!(run["startup"]["millis"].as_u64().unwrap() >= ms);
    assert!(!placement.to_string().contains(MAC));
    lan.none();
}

#[test]
fn relay_checks_its_own_policy_and_shares_one_packet_across_clients() {
    let lan = Lan::new(true, 20);
    let first = lan.start(&["run", "-t", "box", "--", "echo first"]);
    lan.packet();
    let second = lan
        .w
        .xt(&["lease", "-t", "box", "--ttl", "20s"])
        .env("XT_STATE_DIR", lan.w.root.join("other"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Each caller has its own state. The relay coalesces the wake, then
    // the destination worker arbitrates the slot once online.
    let other = lan.w.root.join("other/runs");
    wait_until("shared wake", || {
        fs::read_dir(&other).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                fs::read_to_string(entry.path().join("placement.json"))
                    .is_ok_and(|source| source.contains("\"sent\": false"))
            })
        })
    });
    lan.none();
    lan.online();
    let out = completed(second, 0);
    let id = text(&out.stdout);
    assert!(id.starts_with("l-"));
    let release = lan.w.xt(&["release", id.trim()]).env("XT_STATE_DIR", lan.w.root.join("other")).output().unwrap();
    assert!(release.status.success(), "{}", text(&release.stderr));
    assert_eq!(text(&completed(first, 0).stdout), "first\n");
    assert_eq!(lan.placements()[0]["decision"]["wakes"]["box"]["via"], "relay");
    lan.none();
}

#[test]
fn no_wake_on_inspection_authentication_failure_or_available_alternative() {
    let lan = Lan::new(false, 3);
    let target = lan.w.run(&["targets", "--json"]);
    assert!(target.status.success(), "{}", text(&target.stderr));
    let shown: Value = serde_json::from_slice(&target.stdout).unwrap();
    let target = shown["targets"].as_array().unwrap().iter().find(|t| t["name"] == "box").unwrap();
    assert_eq!(target["wake"]["wait_seconds"], 3);
    assert_eq!(target["free_slots"], serde_json::json!([]));
    assert!(!shown.to_string().contains(MAC));
    let _ = lan.w.run(&["targets", "--probe", "box"]);
    let report: Value = serde_json::from_slice(&lan.w.run(&["targets", "--json"]).stdout).unwrap();
    let row = report["targets"].as_array().unwrap().iter().find(|t| t["name"] == "box").unwrap();
    assert_eq!(row["probe_failure"]["reason"], "unreachable");
    assert_eq!(row["free_slots"], serde_json::json!([]));
    lan.none();
    assert_eq!(
        text(&completed(lan.start(&["run", "-t", "pool", "--", "echo alternative"]), 0).stdout),
        "alternative\n"
    );
    lan.none();
    let denied = Lan::new(false, 3);
    fs::write(denied.w.root.join("denied"), "").unwrap();
    let out = completed(denied.start(&["run", "-t", "box", "--", "true"]), 125);
    assert!(text(&out.stderr).contains("SSH credentials"), "{}", text(&out.stderr));
    denied.none();
}

#[test]
fn short_window_probes_again_and_bounds_a_stalled_connection() {
    let lan = Lan::new(false, 2);
    let child = lan.start(&["run", "-t", "box", "--", "echo awake"]);
    lan.packet();
    lan.online();
    assert_eq!(text(&completed(child, 0).stdout), "awake\n");

    let slow = Lan::new(false, 2);
    let child = slow.start(&["run", "-t", "box", "--", "touch forbidden"]);
    slow.packet();
    fs::write(slow.w.root.join("stall"), "").unwrap();
    let start = std::time::Instant::now();
    let out = completed(child, 125);
    assert!(slow.w.root.join("probing").exists());
    assert!(start.elapsed() < Duration::from_secs(6));
    assert!(text(&out.stderr).contains("did not answer"));
    assert!(!slow.w.src(1).join("forbidden").exists());
}

#[test]
fn timeout_refuses_without_a_launch_or_a_second_packet() {
    let lan = Lan::new(false, 2);
    let first = lan.start(&["run", "-t", "box", "--", "touch forbidden"]);
    lan.packet();
    let second = lan.start(&["run", "-t", "box", "--", "echo other"]);
    for child in [first, second] {
        let out = completed(child, 125);
        assert!(text(&out.stderr).contains("did not answer"), "{}", text(&out.stderr));
    }
    lan.none();
    assert!(!lan.w.src(1).join("forbidden").exists());
    assert_eq!(lan.placements().iter().filter(|p| p["decision"]["wakes"]["box"]["sent"] == true).count(), 1);
}

#[test]
fn wake_does_not_bypass_inventory_or_relay_authorization() {
    let lan = Lan::new(true, 20);
    let child = lan.start(&["run", "-t", "box", "--need", "git>=999", "--", "touch forbidden"]);
    lan.packet();
    lan.online();
    let out = completed(child, 125);
    assert!(text(&out.stderr).contains("git"), "{}", text(&out.stderr));
    assert!(!lan.w.src(1).join("forbidden").exists());

    let denied = Lan::new(true, 3);
    let key = common::agent(&denied.w, &["box"], 0);
    let out = denied.w.xt(&["run", "-t", "box", "--", "true"]).env("XT_KEY", key).output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("relay outside agent grant"), "{}", text(&out.stderr));
    denied.none();
}

#[test]
fn hold_blocks_waking_and_cancellation_after_send_keeps_the_receipt() {
    let lan = Lan::new(false, 20);
    assert!(lan.w.run(&["hold", "box"]).status.success());
    let child = lan.start(&["run", "-t", "box", "--", "touch forbidden"]);
    wait_until("held before wake", || lan.placements().iter().any(|p| p["decision"]["reasons"]["box"] == "held"));
    lan.none();
    assert!(lan.w.run(&["unhold", "box"]).status.success());
    lan.packet();
    // SAFETY: this test owns the unreaped child.
    unsafe {
        assert_eq!(libc::kill(child.id() as i32, libc::SIGINT), 0);
    }
    completed(child, 130);
    assert_eq!(lan.placements()[0]["decision"]["wakes"]["box"]["sent"], true);
    lan.online();
    assert!(!lan.w.src(1).join("forbidden").exists());
    lan.none();
}

#[test]
fn relay_refuses_unlisted_devices_and_respects_maintenance_drain() {
    for draining in [true, false] {
        let lan = Lan::new(true, 3);
        let relay = lan.w.root.join("relay");
        if draining {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_xtd"))
                .args(["worker", "drain"])
                .arg(&relay)
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", text(&output.stderr));
        } else {
            fs::write(relay.join("queue.toml"), "slots=1").unwrap();
        }
        let out = completed(lan.start(&["run", "-t", "box", "--", "touch forbidden"]), 125);
        assert!(text(&out.stderr).contains("wake failed"), "{}", text(&out.stderr));
        lan.none();
        assert!(!lan.w.src(1).join("forbidden").exists());
    }
}

#[test]
fn bad_wake_settings_are_refused_before_any_connection() {
    let w = World::new("");
    let base = fs::read_to_string(&w.config).unwrap();
    for settings in [
        "via='box'",
        "via='here'",
        "via='missing'",
        "via='box',mac='02:00:00:00:00:01'",
        "mac='00:00:00:00:00:00',broadcast='127.0.0.1'",
        "mac='01:00:00:00:00:01',broadcast='127.0.0.1'",
        "mac='02:00:00:00:00:01',broadcast='8.8.8.8'",
        "mac='02:00:00:00:00:01',broadcast='127.0.0.1',wait='0'",
        "mac='02:00:00:00:00:01',broadcast='127.0.0.1',extra=1",
    ] {
        fs::write(&w.config, base.replace("[targets.box]", &format!("[targets.box]\nwake={{ {settings} }}"))).unwrap();
        let output = w.run(&["targets", "--json"]);
        assert_eq!(output.status.code(), Some(125), "{settings} {}", text(&output.stderr));
    }
}
