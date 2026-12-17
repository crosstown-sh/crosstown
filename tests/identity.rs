//! Drive the enrolled daemon with disposable signers. Never access an OS
//! keychain or use the normal client's state directory in these tests.
mod common;

use common::{World, text, wait_until};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::DirBuilderExt, net::UnixStream},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

fn hex(b: &[u8]) -> String {
    b.iter().map(|v| format!("{v:02x}")).collect()
}
fn public(k: &Ed25519KeyPair) -> String {
    hex(k.public_key().as_ref())
}

fn roster(admin: &Ed25519KeyPair, revision: u64, devices: Vec<String>) -> String {
    let message = json!(["crosstown/roster/v1", public(admin), revision, devices]);
    let signature = hex(admin.sign(message.to_string().as_bytes()).as_ref());
    json!({"revision":revision,"devices":devices,"signature":signature}).to_string()
}

fn request(path: &Path, device: &Ed25519KeyPair, op: &str) -> Value {
    let mut socket = BufReader::new(UnixStream::connect(path).unwrap());
    socket.get_ref().set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut message = String::new();
    socket.read_line(&mut message).unwrap();
    let hello: Value = serde_json::from_str(&message).unwrap();
    assert_eq!(hello["enrolled"], true);
    let command = json!({"op":op});
    let payload = json!(["crosstown/local-request/v2", hello["challenge"], 0, public(device), command]);
    let signature = hex(device.sign(payload.to_string().as_bytes()).as_ref());
    let signed = json!({"device":public(device),"sequence":0,"request":command,"signature":signature});
    writeln!(socket.get_mut(), "{signed}").unwrap();
    message.clear();
    socket.read_line(&mut message).unwrap();
    serde_json::from_str(&message).unwrap()
}

#[test]
fn enrolled_daemon_applies_public_imports_without_a_restart_or_a_keychain() {
    let w = World::new("");
    let root = tempfile::Builder::new().prefix("xt-roster-").tempdir_in("/tmp").unwrap();
    let dir = root.path().join("identity");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let socket = root.path().join("daemon/gate");
    let make = |n| Ed25519KeyPair::from_seed_unchecked(&[n; 32]).unwrap();
    let (admin, device, second, outsider) = (make(11), make(12), make(13), make(14));
    let pin = json!({"admin":public(&admin),"device":public(&device)});
    fs::write(dir.join("pin.json"), pin.to_string()).unwrap();
    let first = roster(&admin, 1, vec![public(&device)]);
    fs::write(dir.join("roster-00000000000000000001.json"), &first).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_xtd"))
        .args(["serve", "--idle-seconds", "15"])
        .env("XT_CONFIG", &w.config)
        .env("XT_STATE_DIR", root.path())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("daemon started", || socket.exists());
    assert_eq!(request(&socket, &device, "status")["pid"], child.id());
    assert_eq!(request(&socket, &second, "stop")["type"], "error");
    let import = |signed: String| {
        let path = root.path().join("update.json");
        fs::write(&path, signed).unwrap();
        w.xt(&["device", "import", path.to_str().unwrap()])
            .env_remove("XT_KEY")
            .env("XT_STATE_DIR", root.path())
            .output()
            .unwrap()
    };
    assert!(!import(roster(&outsider, 2, vec![public(&outsider)])).status.success());
    assert_eq!(request(&socket, &outsider, "status")["type"], "error");
    let change = import(roster(&admin, 2, vec![public(&second)]));
    assert!(change.status.success(), "{}", text(&change.stderr));
    assert_eq!(request(&socket, &device, "stop")["type"], "error");
    assert!(!import(first).status.success());
    assert_eq!(request(&socket, &second, "status")["pid"], child.id());
    assert_eq!(request(&socket, &second, "stop")["type"], "stopped");
    assert!(child.wait().unwrap().success());
}

#[test]
fn agent_can_run_and_inspect_only_its_own_work() {
    let w = World::new("");
    let token = common::agent(&w, &["here"], 0);
    let run = |args: &[&str]| {
        w.xt(args).env("XT_KEY", &token).env("ALLOWED_TOKEN", "yes").env("UNLISTED_TOKEN", "no").output().unwrap()
    };
    for args in [
        &["agent", "new", "other", "--targets", "box"][..],
        &["agent", "revoke", "builder"],
        &["device", "export"],
        &["setup", "shims"],
        &["hold", "here"],
        &["daemon", "stop"],
        &["run", "-t", "box", "--", "true"],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(125), "{args:?} {}", text(&out.stderr));
        assert!(!text(&out.stderr).contains(&token));
    }
    assert_eq!(fs::read_dir(&w.host).unwrap().count(), 0);
    assert!(w.run(&["run", "-t", "here", "--", "echo member"]).status.success());
    let list = || serde_json::from_slice::<Value>(&run(&["ps", "--all", "--json"]).stdout).unwrap();
    assert_eq!(list()["runs"], json!([]));
    let member = serde_json::from_slice::<Value>(&w.run(&["ps", "--all", "--json"]).stdout).unwrap();
    let id = member["runs"][0]["id"].as_str().unwrap();
    assert!(!run(&["logs", id]).status.success());
    assert!(!run(&["cancel", id]).status.success());
    let out = run(&["run", "-t", "here", "--", r#"echo "$ALLOWED_TOKEN/$UNLISTED_TOKEN/$XT_KEY""#]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "yes//\n");
    let rows = list();
    assert_eq!(rows["runs"][0]["principal"]["name"], "builder");
    assert!(!rows.to_string().contains(&token));
    let ledger = fs::read_dir(w.state.join("ledger")).unwrap().next().unwrap().unwrap().path();
    let data = fs::read_to_string(ledger).unwrap();
    assert!(data.contains("builder") && !data.contains(&token));
    let summary = w.run(&["agent", "ls", "--json"]);
    assert_eq!(serde_json::from_slice::<Value>(&summary.stdout).unwrap()["agents"][0]["usage"]["runs"], 1);
}

#[test]
fn rules_do_not_need_config_and_only_report_grant_usage_from_the_issuer() {
    let w = World::new("");
    fs::remove_file(&w.config).unwrap();
    let member = w.xt(&["rules", "--json"]).env("XT_STATE_DIR", "/dev/null").output().unwrap();
    assert!(member.status.success(), "{}", text(&member.stderr));
    let general: Value = serde_json::from_slice(&member.stdout).unwrap();
    assert!(general["agent"].is_null());
    assert_eq!(general["guide"], include_str!("../docs/agent-rules.md"));
    let token = common::agent_period(&w, &["here"], 7_500_000, true);
    let inspect = || {
        let out = w.xt(&["rules", "--json"]).env("XT_KEY", &token).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(!text(&out.stdout).contains("ALLOWED_TOKEN"));
        assert!(!text(&out.stdout).contains(&token));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        report["agent"].clone()
    };
    let local = inspect();
    assert_eq!(local["name"], "builder");
    assert_eq!(local["period"], "monthly");
    assert_eq!(local["budget_usd_micros"], 7_500_000);
    assert_eq!(local["usage"]["held_usd_micros"], 0);
    assert_eq!(local["issuing_device"], true);
    let admin = Ed25519KeyPair::from_seed_unchecked(&[21; 32]).unwrap();
    let other = public(&Ed25519KeyPair::from_seed_unchecked(&[24; 32]).unwrap());
    let root = w.state.join("identity");
    let mut list: Value =
        serde_json::from_slice(&fs::read(root.join("roster-00000000000000000001.json")).unwrap()).unwrap();
    let devices = list["devices"].as_array_mut().unwrap();
    devices.push(json!(other));
    devices.sort_by_key(|d| d.to_string());
    let msg = json!(["crosstown/roster/v2", public(&admin), 2, list["devices"], list["agents"]]);
    list["revision"] = json!(2);
    list["signature"] = json!(hex(admin.sign(msg.to_string().as_bytes()).as_ref()));
    fs::write(root.join("roster-00000000000000000002.json"), list.to_string()).unwrap();
    fs::write(root.join("pin.json"), json!({"admin":public(&admin),"device":other}).to_string()).unwrap();
    let remote = inspect();
    assert_eq!(remote["issuing_device"], false);
    assert!(remote["usage"].is_null());
    let invalid = w.xt(&["rules"]).env("XT_KEY", "invalid").output().unwrap();
    assert_eq!(invalid.status.code(), Some(125));
    assert!(invalid.stdout.is_empty());
}

// Agent guide recovery path. A collection error follows a command that
// really did run. A scoped caller can establish the outcome without retrying.
#[test]
fn agent_can_recover_a_run_after_collection_fails_without_repeating_work() {
    let w = World::new("");
    let key = common::agent(&w, &["here"], 0);
    let call = |args: &[&str], code| {
        let out = w.xt(args).env("XT_KEY", &key).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}: {}", text(&out.stderr));
        assert!(!text(&out.stdout).contains(&key) && !text(&out.stderr).contains(&key));
        text(&out.stdout)
    };
    let parse = |args: &[&str], code| serde_json::from_str::<Value>(&call(args, code)).unwrap();
    assert!(call(&["--help"], 0).contains("classify"));
    assert!(call(&["classify", "cargo", "test"], 0).starts_with("test"));
    let report = parse(&["targets", "--json"], 0);
    assert_eq!(report["targets"].as_array().unwrap().len(), 1);
    assert_eq!(report["targets"][0]["name"], "here");
    let out = call(
        &[
            "run",
            "-t",
            "here",
            "--paid",
            "never",
            "--junit",
            "absent.xml",
            "--",
            "sh",
            "-c",
            "echo once >> calls; echo finished",
        ],
        125,
    );
    assert_eq!(out.trim(), "finished");
    let runs = parse(&["ps", "--all", "--json"], 0);
    let run = &runs["runs"][0];
    assert_eq!(run["exit"], 125);
    let id = run["id"].as_str().unwrap();
    let placement = parse(&["logs", "--placement", id], 0);
    assert!(placement["summary"].as_str().unwrap().contains("here"));
    assert!(call(&["logs", id], 0).contains("finished"));
    let results = parse(&["results", id, "--json"], 125);
    assert_eq!(results["report"]["command_exit"], 0);
    assert!(!results["report"]["errors"].as_array().unwrap().is_empty());
    assert_eq!(fs::read_to_string(w.repo.join("calls")).unwrap(), "once\n");
}

#[test]
fn invalid_keys_and_tampered_limits_never_fall_back_to_a_member() {
    let w = World::new("");
    let token = common::agent(&w, &["here"], 0);
    let call = |key: &str| w.xt(&["run", "-t", "here", "--", "touch executed"]).env("XT_KEY", key).output().unwrap();
    for key in ["invalid", &format!("xt1_{}", "aa".repeat(32))] {
        assert_eq!(call(key).status.code(), Some(125));
    }
    let path = w.state.join("identity/roster-00000000000000000001.json");
    let data = fs::read_to_string(&path).unwrap();
    fs::write(path, data.replace("\"budget_usd_micros\":0", "\"budget_usd_micros\":5000000")).unwrap();
    let out = call(&token);
    assert!(text(&out.stderr).contains("invalid admin signature"), "{}", text(&out.stderr));
    assert!(!w.repo.join("executed").exists());
}

#[test]
fn importing_revocation_invalidates_a_waiting_explicit_run() {
    let w = World::new("");
    let token = common::agent(&w, &["here"], 0);
    w.run(&["hold", "here"]);
    let child = w
        .xt(&["run", "-t", "here", "--", "touch executed"])
        .env("XT_KEY", &token)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    w.wait_for_runs("queued", 1);
    assert!(w.run(&["device", "import", w.root.join("revoke.json").to_str().unwrap()]).status.success());
    w.run(&["release", "here"]);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(!w.repo.join("executed").exists());
}

#[test]
fn revocation_cancels_active_agent_work_via_the_existing_supervisor() {
    let w = World::new("");
    let token = common::agent(&w, &["here"], 0);
    let mut child = w
        .xt(&["run", "-t", "here", "--", "touch started; exec sleep 30"])
        .env("XT_KEY", token)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("tool started", || w.repo.join("started").exists());
    let change = w.run(&["device", "import", w.root.join("revoke.json").to_str().unwrap()]);
    assert!(change.status.success(), "{}", text(&change.stderr));
    wait_until("agent stopped", || child.try_wait().unwrap().is_some());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("revoked"));
    let ps = w.run(&["ps", "--json", "--all"]);
    let rows: Value = serde_json::from_slice(&ps.stdout).unwrap();
    assert_eq!(rows["runs"][0]["state"], "cancelled");
}

#[test]
fn signed_agent_ticket_refuses_a_changed_command_before_claim() {
    let w = World::new("");
    let token = common::agent(&w, &["here"], 0);
    assert!(w.run(&["hold", "here"]).status.success());
    let child = w
        .xt(&["run", "-t", "here", "--", "touch executed"])
        .env("XT_KEY", &token)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let queued = || {
        fs::read_dir(w.state.join("queue"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|v| v == "json"))
    };
    wait_until("agent ticket", || queued().is_some());
    let path = queued().unwrap();
    let mut ticket: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let proof = w.state.join("runs").join(ticket["id"].as_str().unwrap()).join("agent-request.json");
    assert!(!fs::read_to_string(proof).unwrap().contains(&token));
    ticket["demand"]["key"] = json!("substitution");
    fs::write(path.with_extension("edited"), ticket.to_string()).unwrap();
    fs::rename(path.with_extension("edited"), path).unwrap();
    w.run(&["release", "here"]);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("agent request changed"));
    assert!(!w.repo.join("executed").exists());
}

#[test]
fn scoped_leases_separate_member_work_and_record_the_agent() {
    let w = World::new("");
    let token = common::agent(&w, &["here"], 0);
    let call = |args: &[&str]| {
        w.xt(args).env("XT_KEY", &token).env("ALLOWED_TOKEN", "allowed").env("HIDDEN_TOKEN", "hidden").output().unwrap()
    };
    let member = w.run(&["lease", "-t", "here"]);
    assert!(member.status.success(), "{}", text(&member.stderr));
    let lease = text(&member.stdout).trim().to_owned();
    for args in [
        &["lease", "-t", "box"][..],
        &["session", "-t", "box", "--detach"],
        &["release", "here"],
        &["release", &lease],
        &["exec", &lease, "--", "touch wrong"],
    ] {
        let out = call(args);
        assert_eq!(out.status.code(), Some(125), "{args:?} {}", text(&out.stderr));
    }
    assert_eq!(fs::read_dir(&w.host).unwrap().count(), 0);
    assert_eq!(serde_json::from_slice::<Value>(&call(&["leases", "--json"]).stdout).unwrap()["leases"], json!([]));
    assert!(!w.repo.join("wrong").exists());
    assert!(w.run(&["release", &lease]).status.success());
    let own = call(&["lease", "-t", "here"]);
    assert!(own.status.success(), "{}", text(&own.stderr));
    let id = text(&own.stdout).trim().to_string();
    let exec = call(&["exec", &id, "--", r#"echo "$ALLOWED_TOKEN/$HIDDEN_TOKEN/$XT_KEY""#]);
    assert!(exec.status.success(), "{}", text(&exec.stderr));
    assert_eq!(text(&exec.stdout), "allowed//\n");
    let leases = call(&["leases", "--all", "--json"]);
    let rows = serde_json::from_slice::<Value>(&leases.stdout).unwrap();
    assert_eq!(rows["leases"].as_array().unwrap().len(), 1);
    assert_eq!(rows["leases"][0]["principal"]["name"], "builder");
    let run = rows["leases"][0]["last_run"].as_str().unwrap();
    let proof = w.state.join("runs").join(run).join("agent-request.json");
    assert!(proof.is_file());
    assert!(!text(&leases.stdout).contains(&token));
    assert!(call(&["release", &id]).status.success());
}

#[test]
fn scoped_sessions_use_a_single_command_authorisation_and_filter_attachments() {
    let w = World::new("");
    let token = common::agent(&w, &["here", "box"], 0);
    let call = |args: &[&str]| w.xt(args).env("XT_KEY", &token).env("UNLISTED_TOKEN", "hidden").output().unwrap();
    let member = w.run(&["session", "-t", "here", "--name", "private", "--detach", "--ttl", "20s", "--", "sleep 20"]);
    assert!(member.status.success(), "{}", text(&member.stderr));
    let id = text(&member.stdout).trim().to_string();
    assert!(!call(&["attach", "private"]).status.success());
    assert!(!call(&["attach", &id]).status.success());
    assert!(!call(&["release", &id]).status.success());
    assert!(w.run(&["release", &id]).status.success());
    for target in ["here", "box"] {
        let out = call(&[
            "session",
            "-t",
            target,
            "--name",
            "work",
            "--detach",
            "--ttl",
            "25s",
            "--",
            r#"read value; echo "heard-$value/$UNLISTED_TOKEN/$XT_KEY/end""#,
        ]);
        assert!(out.status.success(), "{target} {}", text(&out.stderr));
        let rows = serde_json::from_slice::<Value>(&call(&["sessions", "--all", "--json"]).stdout).unwrap();
        assert!(
            rows["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|l| l["principal"]["name"] == "builder" && l["session"] == "work")
        );
        let mut p = w
            .xt(&["attach", "work"])
            .env("XT_KEY", &token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        p.stdin.take().unwrap().write_all(b"yes\n").unwrap();
        let out = p.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(text(&out.stdout).contains("heard-yes///end"), "{}", text(&out.stdout));
        let runs = serde_json::from_slice::<Value>(&call(&["ps", "--all", "--json"]).stdout).unwrap();
        assert!(
            runs["runs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["target"] == target && r["principal"]["name"] == "builder")
        );
    }
}

#[test]
fn revocation_stops_the_agent_terminal_and_releases_an_idle_ssh_reservation() {
    let w = World::new("");
    let token = common::agent(&w, &["here", "box"], 0);
    let call = |args: &[&str]| w.xt(args).env("XT_KEY", &token).output().unwrap();
    let reservation = call(&["lease", "-t", "box", "--ttl", "1m"]);
    assert!(reservation.status.success(), "{}", text(&reservation.stderr));
    let shell = call(&["session", "-t", "here", "--detach", "--ttl", "1m", "--", "echo $$ > pg; sleep 35"]);
    assert!(shell.status.success(), "{}", text(&shell.stderr));
    wait_until("session running", || w.repo.join("pg").exists());
    let pid = fs::read_to_string(w.repo.join("pg")).unwrap().trim().parse().unwrap();
    assert!(w.run(&["device", "import", w.root.join("revoke.json").to_str().unwrap()]).status.success());
    wait_until("revoked program exited", || !common::alive_group(pid));
    assert!(!call(&["sessions"]).status.success());
    wait_until("idle and busy leases closed", || {
        let o = w.run(&["leases", "--json"]);
        o.status.success() && serde_json::from_slice::<Value>(&o.stdout).unwrap()["leases"] == json!([])
    });
    let slots = w.run(&["targets", "--probe", "box"]);
    assert_eq!(serde_json::from_slice::<Value>(&slots.stdout).unwrap()["slots"][0]["busy"], false);
}

#[test]
fn forged_session_delegation_is_refused_before_any_command() {
    let w = World::new("");
    let token = common::agent(&w, &["here"], 0);
    let out = w.xt(&["lease", "-t", "here"]).env("XT_KEY", &token).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let id = text(&out.stdout).trim().to_string();
    let path = w.state.join("leases").join(format!("{id}.json"));
    let mut lease: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    lease["session"] = json!("forged");
    fs::write(path, lease.to_string()).unwrap();
    let mut p = Command::new(env!("CARGO_BIN_EXE_xtd"))
        .args(["__session", &id, "--", "touch wrong"])
        .current_dir(&w.repo)
        .env("XT_CONFIG", &w.config)
        .env("XT_STATE_DIR", &w.state)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    p.stdin.take().unwrap().write_all("00".repeat(64).as_bytes()).unwrap();
    let out = p.wait_with_output().unwrap();
    assert!(text(&out.stderr).contains("invalid signature"), "{}", text(&out.stderr));
    assert!(!out.status.success());
    assert!(!w.repo.join("wrong").exists());
    assert!(w.run(&["release", &id]).status.success());
}

#[test]
fn peer_listener_requires_a_member_a_private_address_and_a_local_offer() {
    let w = World::new("");
    for (args, credential, expected) in [
        (&["--listen", "0.0.0.0:0"][..], false, "specific private"),
        (&["--relay", "127.0.0.1:1"], false, "--worker-dir"),
        (&["--relay", "0.0.0.0:1", "--worker-dir", "/tmp", "--allow-key", "x"], false, "private relay"),
        (
            &["--listen", "127.0.0.1:0", "--relay", "127.0.0.1:1", "--worker-dir", "/tmp", "--allow-key", "x"],
            false,
            "pair this device",
        ),
        (&["--listen", "127.0.0.1:0", "--target", "box"], false, "only a local target"),
        (&["--listen", "127.0.0.1:0", "--allow-agents"], false, "--target"),
        (&["--listen", "127.0.0.1:0"], true, "agent credentials"),
        (&["--listen", "127.0.0.1:0"], false, "pair this device"),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xtd"));
        cmd.arg("peer")
            .args(args)
            .env_clear()
            .env("HOME", &w.root)
            .env("XT_CONFIG", &w.config)
            .env("XT_STATE_DIR", &w.state);
        if credential {
            cmd.env("XT_KEY", "invalid");
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(expected), "{err}");
    }
    let key = Ed25519KeyPair::from_seed_unchecked(&[20; 32]).unwrap();
    let out = w.xt(&["peer", &public(&key), "--address", "127.0.0.1:1"]).env_remove("XT_KEY").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("pair this device"));
}
