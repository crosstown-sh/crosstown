mod common;
use common::{World, text, wait_until};
use serde_json::Value;
use std::{
    fs,
    process::{Child, Command, Output, Stdio},
};

fn world(slots: u32) -> World {
    let w = World::new("");
    let cfg = fs::read_to_string(&w.config).unwrap().replacen(
        "slots = 1",
        &format!("worker_queue = true\nslots = {slots}"),
        1,
    );
    fs::write(&w.config, cfg).unwrap();
    fs::write(w.host.join("queue.toml"), format!("slots = {slots}\n")).unwrap();
    w
}

fn client(w: &World, who: &str, args: &[&str]) -> Command {
    let mut cmd = w.xt(args);
    cmd.env("XT_STATE_DIR", w.root.join(who));
    for key in [
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CODEX_THREAD_ID",
        "CURSOR_AGENT",
        "GEMINI_CLI",
        "AMP_CURRENT_THREAD_ID",
        "AGENT_THREAD_ID",
    ] {
        cmd.env_remove(key);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}
fn ok(out: Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout).trim().to_string()
}

fn book(w: &World) -> Value {
    fs::read(w.host.join("run/worker-queue.json"))
        .ok()
        .map(|d| serde_json::from_slice(&d).unwrap())
        .unwrap_or(Value::Null)
}

fn waiting(w: &World, n: usize, child: &mut Child) {
    wait_until("worker queue registration or failure", || {
        child.try_wait().unwrap().is_some() || book(w)["waiting"].as_array().is_some_and(|a| a.len() == n)
    });
    if child.try_wait().unwrap().is_some() {
        panic!("early exit: {}", std::io::read_to_string(child.stderr.take().unwrap()).unwrap());
    }
}

#[test]
fn worker_minimum_runtime_refuses_host_calls_before_checkout() {
    let w = world(1);
    for minimum in ["container", "vm"] {
        fs::write(w.host.join("queue.toml"), format!("slots=1\nminimum_runtime='{minimum}'\n")).unwrap();
        for args in [
            vec!["targets", "--probe", "box"],
            vec!["run", "-t", "box", "--", "touch wrong"],
            vec!["lease", "-t", "box", "--ttl", "15s"],
        ] {
            let out = client(&w, minimum, &args).output().unwrap();
            assert_eq!(out.status.code(), Some(125), "{args:?}: {out:?}");
            assert!(text(&out.stderr).contains("runtime"), "{out:?}");
        }
        assert!(!w.host.join("app.git").exists());
        assert!(book(&w).is_null() || book(&w)["waiting"] == serde_json::json!([]));
    }
}

#[test]
fn worker_rechecks_the_runtime_while_waiting_and_on_a_held_lease() {
    let w = world(1);
    let lease = ok(client(&w, "holder", &["lease", "-t", "box", "--ttl", "2m"]).output().unwrap());
    let mut job = client(&w, "waiting", &["run", "-t", "box", "--timeout", "20s", "--", "echo wrong"]).spawn().unwrap();
    waiting(&w, 1, &mut job);
    fs::write(w.host.join("next"), "slots=1\nminimum_runtime='container'\n").unwrap();
    fs::rename(w.host.join("next"), w.host.join("queue.toml")).unwrap();
    let result = job.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(125), "{result:?}");
    assert!(text(&result.stderr).contains("runtime"), "{result:?}");
    let out = client(&w, "holder", &["exec", &lease, "--", "touch ../../../../unexpected"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(!w.root.join("unexpected").exists());
    ok(client(&w, "holder", &["release", &lease]).output().unwrap());
    fs::write(w.host.join("queue.toml"), "slots=1\n").unwrap();
    assert_eq!(ok(client(&w, "next", &["run", "-t", "box", "--", "echo restored"]).output().unwrap()), "restored");
}

#[test]
fn lease_and_command_share_a_worker_across_independent_clients() {
    let w = world(1);
    let lease = ok(client(&w, "owner", &["lease", "-t", "box", "--ttl", "1m"]).output().unwrap());
    assert_eq!(ok(client(&w, "owner", &["exec", &lease, "--", "cat a.txt"]).output().unwrap()), "a1");
    let mut agent = client(&w, "bot", &["run", "-t", "box", "--", "echo agent >> ../../../../sequence"])
        .env("CLAUDECODE", "1")
        .spawn()
        .unwrap();
    waiting(&w, 1, &mut agent);
    let mut first =
        client(&w, "person1", &["run", "-t", "box", "--", "echo first >> ../../../../sequence"]).spawn().unwrap();
    waiting(&w, 2, &mut first);
    let mut second =
        client(&w, "person2", &["run", "-t", "box", "--", "echo second >> ../../../../sequence"]).spawn().unwrap();
    waiting(&w, 3, &mut second);
    let check = |args: &[&str]| ok(client(&w, "observer", args).env("PATH", "/usr/bin:/bin").output().unwrap());
    assert!(check(&["targets"]).contains("worker availability unknown"));
    let probe: Value = serde_json::from_str(&check(&["targets", "--probe", "box"])).unwrap();
    assert_eq!(probe["worker_queue"], serde_json::json!({"waiting":3,"offered":[]}));
    let snapshot: Value = serde_json::from_str(&check(&["targets", "--json"])).unwrap();
    let target = snapshot["targets"].as_array().unwrap().iter().find(|t| t["name"] == "box").unwrap();
    assert_eq!(target["free_slots"], serde_json::json!([]));
    assert_eq!(target["reading"]["worker_queue"], probe["worker_queue"]);
    let list = check(&["targets"]);
    assert!(list.contains("3 waiting, 0 offered") && list.contains("busy on worker"), "{list}");
    assert!(!w.root.join("sequence").exists());
    ok(client(&w, "owner", &["release", &lease]).output().unwrap());
    for child in [first, second, agent] {
        ok(child.wait_with_output().unwrap());
    }
    assert_eq!(fs::read_to_string(w.root.join("sequence")).unwrap(), "first\nsecond\nagent\n");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn owner_policy_holds_a_worker_ticket_without_consuming_a_slot() {
    check_wait("idle_for='99999d'", "idle");
}

#[test]
fn worker_checks_hours_again_after_tool_preparation() {
    let w = world(1);
    let (launch, _) = crosstown::worker_queue::Launch::command("run", "app", 1, "example", b"{}").unwrap();
    launch.confirm(&w.host, true, None).unwrap();
    fs::write(w.host.join("queue.toml"), format!("slots=1\n{}", common::closed_hours())).unwrap();
    let why = launch.confirm(&w.host, true, None).unwrap_err();
    assert!(why.to_string().contains("outside owner hours"), "{why}");
    fs::write(w.host.join("queue.toml"), "slots=1\nhours='12:00-12:00'").unwrap();
    assert!(launch.confirm(&w.host, true, None).is_err());
}

#[test]
fn closed_hours_let_running_work_finish_and_queue_new_work() {
    check_wait(&common::closed_hours(), "outside owner hours (UTC)");
}

fn check_wait(rule: &str, expected: &str) {
    let w = world(2);
    let policy = |contents: &str| {
        fs::write(w.host.join("next"), contents).unwrap();
        fs::rename(w.host.join("next"), w.host.join("queue.toml")).unwrap();
    };
    let ongoing = client(
        &w,
        "first",
        &[
            "run",
            "-t",
            "box",
            "--timeout",
            "30s",
            "--",
            "touch ../../../../started; while [ ! -f ../../../../finish ]; do sleep 0.1; done; echo done",
        ],
    )
    .spawn()
    .unwrap();
    wait_until("first command", || w.root.join("started").exists());
    policy(&format!("slots=2\n{rule}\n"));
    let mut queued =
        client(&w, "second", &["run", "-t", "box", "--", "echo ran >> ../../../../result"]).spawn().unwrap();
    waiting(&w, 1, &mut queued);
    let check = |args: &[&str]| ok(client(&w, "observer", args).output().unwrap());
    let probe: Value = serde_json::from_str(&check(&["targets", "--probe", "box"])).unwrap();
    assert_eq!(probe["worker_queue"]["waiting"], 1);
    assert_eq!(probe["worker_queue"]["offered"], serde_json::json!([]));
    let reason = probe["worker_queue"]["owner_wait"].as_str().unwrap();
    assert!(reason.contains(expected), "{reason}");
    let report: Value = serde_json::from_str(&check(&["targets", "--json"])).unwrap();
    let target = report["targets"].as_array().unwrap().iter().find(|t| t["name"] == "box").unwrap();
    assert_eq!(target["owner_wait"], reason);
    assert_eq!(target["free_slots"], serde_json::json!([]));
    assert!(check(&["targets"]).contains(reason));
    fs::write(w.root.join("finish"), "").unwrap();
    assert_eq!(ok(ongoing.wait_with_output().unwrap()), "done");
    assert!(!w.root.join("result").exists());
    assert!(queued.try_wait().unwrap().is_none());
    policy("slots=2\n");
    wait_until("owner opened the queue", || queued.try_wait().unwrap().is_some());
    ok(queued.wait_with_output().unwrap());
    assert_eq!(fs::read_to_string(w.root.join("result")).unwrap(), "ran\n");
}

#[test]
fn drain_finishes_the_existing_queue_and_lease_but_rejects_new_tickets() {
    let w = world(1);
    let manage = |op: &str| -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_xtd"))
            .args(["worker", op])
            .arg(&w.host)
            .env_remove("XT_KEY")
            .output()
            .unwrap();
        serde_json::from_str(&ok(output)).unwrap()
    };
    let lease = ok(client(&w, "owner", &["lease", "-t", "box", "--ttl", "1m"]).output().unwrap());
    let mut pending = client(&w, "registered", &["run", "-t", "box", "--", "echo existing"]).spawn().unwrap();
    waiting(&w, 1, &mut pending);
    let report = manage("drain");
    assert_eq!(report["draining"], true);
    assert_eq!(report["drained"], false);
    assert_eq!(report["waiting"], 1);
    assert_eq!(report["occupied"], serde_json::json!([1]));
    assert_eq!(manage("drain"), report);
    assert_eq!(ok(client(&w, "owner", &["exec", &lease, "--", "cat a.txt"]).output().unwrap()), "a1");
    let fresh = client(&w, "late", &["run", "-t", "box", "--", "touch ../../../../unexpected"]).output().unwrap();
    assert_eq!(fresh.status.code(), Some(125), "{}", text(&fresh.stderr));
    assert!(text(&fresh.stderr).contains("draining"), "{}", text(&fresh.stderr));
    assert!(!w.root.join("unexpected").exists());
    ok(client(&w, "owner", &["release", &lease]).output().unwrap());
    assert_eq!(ok(pending.wait_with_output().unwrap()), "existing");
    wait_until("worker drain", || manage("status")["drained"] == true);
    let check = |args: &[&str]| ok(client(&w, "observer", args).output().unwrap());
    let probe: Value = serde_json::from_str(&check(&["targets", "--probe", "box"])).unwrap();
    assert_eq!(probe["worker_queue"]["draining"], true);
    assert!(check(&["targets"]).contains("worker queue: draining"));
    let snapshot: Value = serde_json::from_str(&check(&["targets", "--json"])).unwrap();
    let target = snapshot["targets"].as_array().unwrap().iter().find(|t| t["name"] == "box").unwrap();
    assert_eq!(target["free_slots"], serde_json::json!([]));
    assert_eq!(manage("resume")["draining"], false);
    assert_eq!(check(&["run", "-t", "box", "--", "echo ready"]), "ready");
}

#[test]
fn worker_drain_requires_local_authority_and_reports_unresolved_slots() {
    let w = world(1);
    let manage = |action: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_xtd"));
        c.args(["worker", action]).arg(&w.host).env_remove("XT_KEY");
        c
    };
    let read = |action| -> Value { serde_json::from_str(&ok(manage(action).output().unwrap())).unwrap() };
    assert_eq!(read("drain")["drained"], true);
    for action in ["pause-lending", "resume-lending"] {
        let result = manage(action).output().unwrap();
        assert!(!result.status.success());
        assert!(text(&result.stderr).contains("lending is not configured"));
    }
    for key in ["XT_KEY", "XT_DIRECT_CALLER"] {
        for action in ["resume", "pause-lending", "resume-lending"] {
            let result = manage(action).env(key, "untrusted").output().unwrap();
            assert!(!result.status.success());
            assert!(text(&result.stderr).contains("manage the worker locally"));
        }
    }
    let run = w.host.join("run");
    fs::write(run.join("2.lock"), "").unwrap();
    fs::write(run.join("2.pgid"), "unknown").unwrap();
    let report = read("status");
    assert_eq!(report["unresolved"], serde_json::json!([2]));
    assert_eq!(report["drained"], false);
    assert_eq!(report["draining"], true);
    assert_eq!(fs::read_to_string(run.join("2.pgid")).unwrap(), "unknown");
}

#[test]
fn a_missing_policy_cannot_silently_bypass_worker_admission() {
    let w = world(1);
    fs::remove_file(w.host.join("queue.toml")).unwrap();
    let out = client(&w, "caller", &["run", "-t", "box", "--", "touch must-not-start"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("queue"), "{}", text(&out.stderr));
    assert!(!w.src(1).join("must-not-start").exists());
}

#[test]
fn broken_policy_or_worker_roster_refuses_instead_of_waiting_for_capacity() {
    for signed in [false, true] {
        let (w, key) = if signed {
            let (w, key) = signed_world("box", true);
            fs::write(w.root.join("worker-state/identity/roster-00000000000000000001.json"), "damaged").unwrap();
            (w, Some(key))
        } else {
            let w = world(1);
            fs::write(w.host.join("queue.toml"), "slots='private-worker-value'").unwrap();
            (w, None)
        };
        let mut cmd = w.xt(&["run", "-t", "box", "--timeout", "10s", "--", "touch unexpected"]);
        if let Some(key) = key {
            cmd.env("XT_KEY", key);
        }
        let out = cmd.output().unwrap();
        let error = text(&out.stderr);
        assert_eq!(out.status.code(), Some(125), "{error}");
        assert!(error.contains("worker queue unavailable"), "{error}");
        assert!(!error.contains("private-worker-value"));
        assert!(!w.host.join("app.git").exists());
    }
}

#[test]
fn worker_queue_cancel_and_owner_loss_release_their_places() {
    let w = world(1);
    let lease = ok(client(&w, "owner", &["lease", "-t", "box", "--ttl", "2m"]).output().unwrap());
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let mut child =
            client(&w, &format!("lost-{signal}"), &["run", "-t", "box", "--", "touch must-not-start"]).spawn().unwrap();
        waiting(&w, 1, &mut child);
        // SAFETY: a live unreaped child owns this process identifier.
        assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
        assert!(!child.wait().unwrap().success());
        wait_until("abandoned ticket retired", || book(&w)["waiting"] == serde_json::json!([]));
    }
    ok(client(&w, "owner", &["release", &lease]).output().unwrap());
    assert_eq!(ok(client(&w, "other", &["run", "-t", "box", "--", "echo done"]).output().unwrap()), "done");
    assert!(!w.src(1).join("must-not-start").exists());
}

#[test]
fn worker_queue_enforces_host_capacity_before_checkout() {
    let w = world(2);
    fs::write(w.host.join("queue.toml"), "slots=1").unwrap();
    let out = client(&w, "desk", &["run", "-t", "box", "--", "touch nope"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("exceeds worker capacity"), "{}", text(&out.stderr));
    assert!(!w.host.join("app.git").exists());
    fs::write(w.host.join("queue.toml"), "slots=2\nreserve={disk='9999T'}").unwrap();
    let out = client(&w, "desk", &["run", "-t", "box", "--", "touch nope"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("disk"), "{}", text(&out.stderr));
    assert!(!w.host.join("app.git").exists());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn owner_policy_rechecks_an_existing_lease() {
    let w = world(1);
    let invoke = |args: &[&str]| client(&w, "desk", args).output().unwrap();
    let lease = ok(invoke(&["lease", "-t", "box", "--ttl", "1m"]));
    fs::write(w.host.join("queue.toml"), "slots=1\nidle_for='99999d'").unwrap();
    let out = invoke(&["exec", &lease, "--", "touch ../../../../unexpected"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("idle"), "{}", text(&out.stderr));
    assert!(!w.root.join("unexpected").exists());
    fs::write(w.host.join("queue.toml"), format!("slots=1\n{}", common::closed_hours())).unwrap();
    // The previous refusal left the first checkout unconfirmed. Request
    // a sync so the next command reaches the worker's current policy.
    let out = invoke(&["exec", &lease, "--sync", "--", "touch ../../../../unexpected"]);
    assert!(!out.status.success() && text(&out.stderr).contains("outside owner hours"), "{}", text(&out.stderr));
    assert!(!w.root.join("unexpected").exists());
    ok(invoke(&["release", &lease]));
}

#[test]
fn worker_queue_tracks_commands_inside_leases_across_slots() {
    use std::os::unix::fs::PermissionsExt;
    let w = world(2);
    let lease = ok(client(&w, "owner", &["lease", "-t", "box", "--ttl", "2m"]).output().unwrap());
    let bin = w.root.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(
        bin.join("npm"),
        format!(
            "#!/bin/sh\ncd '{}'\necho \"$XT_SLOT\" >> order\nwhile test ! -e release; do sleep 0.1; done\n",
            w.root.display()
        ),
    )
    .unwrap();
    fs::set_permissions(bin.join("npm"), fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let mut first = client(&w, "owner", &["exec", &lease, "--", "npm", "test"]).env("PATH", &path).spawn().unwrap();
    wait_until("first suite running", || w.root.join("order").exists() || first.try_wait().unwrap().is_some());
    if first.try_wait().unwrap().is_some() {
        panic!("{}", std::io::read_to_string(first.stderr.take().unwrap()).unwrap());
    }
    let mut second =
        client(&w, "other", &["run", "-t", "box", "--", "npm", "test"]).env("PATH", &path).spawn().unwrap();
    waiting(&w, 1, &mut second);
    assert_eq!(book(&w)["active"]["1"][0], "test");
    assert!(book(&w)["waiting"][0]["offer"].is_null());
    // A waiting test cannot take the remaining slot but a pass command fits.
    assert_eq!(ok(client(&w, "third", &["run", "-t", "box", "--", "echo $XT_SLOT"]).output().unwrap()), "2");
    assert_eq!(fs::read_to_string(w.root.join("order")).unwrap(), "1\n");
    fs::write(w.root.join("release"), "").unwrap();
    ok(first.wait_with_output().unwrap());
    ok(second.wait_with_output().unwrap());
    assert_eq!(fs::read_to_string(w.root.join("order")).unwrap(), "1\n2\n");
    ok(client(&w, "owner", &["release", &lease]).output().unwrap());
}

#[test]
fn worker_queue_cannot_be_granted_by_a_tag_or_skipped_by_a_new_caller() {
    let w = world(1);
    let cfg = fs::read_to_string(&w.config).unwrap().replace("worker_queue = true", "tags = ['cap:worker_queue']");
    fs::write(&w.config, &cfg).unwrap();
    let out = client(&w, "client", &["run", "-t", "box", "--need", "cap:worker_queue", "--", "echo bypass"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(!w.host.join("helpers").exists());
    let out = client(&w, "client", &["run", "-t", "box", "--", "echo bypass"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("worker_queue = true"), "{}", text(&out.stderr));
    assert!(!w.host.join("app.git").exists());
    fs::write(&w.config, cfg.replace("[targets.here]", "[targets.here]\nworker_queue = true")).unwrap();
    let out = client(&w, "client", &["targets", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("native owned worker"));
}

fn signed_world(target: &str, agents: bool) -> (World, String) {
    use std::os::unix::fs::DirBuilderExt;
    let w = world(1);
    let token = common::agent(&w, &["box"], 0);
    let worker = w.root.join("worker-state");
    let dir = worker.join("identity");
    fs::DirBuilder::new().mode(0o700).recursive(true).create(&dir).unwrap();
    for name in ["pin.json", "roster-00000000000000000001.json"] {
        fs::copy(w.state.join("identity").join(name), dir.join(name)).unwrap();
    }
    let pin: Value = serde_json::from_slice(&fs::read(dir.join("pin.json")).unwrap()).unwrap();
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("worker_queue = true", &format!("worker_queue = true\nworker_device = {}", pin["device"]));
    fs::write(&w.config, cfg).unwrap();
    fs::write(
        w.host.join("queue.toml"),
        format!("slots=1\n[trust]\nstate_dir='{}'\ntarget='{target}'\nallow_agents={agents}\n", worker.display()),
    )
    .unwrap();
    (w, token)
}

fn revoke(w: &World) {
    fs::copy(w.root.join("revoke.json"), w.root.join("worker-state/identity/roster-00000000000000000002.json"))
        .unwrap();
}

#[test]
fn signed_worker_checks_its_own_roster_and_policy_before_checkout() {
    for (target, agents, revoked, reason) in [
        ("box", false, false, "does not accept agent"),
        ("other", true, false, "outside agent grant"),
        ("box", true, true, "revoked"),
    ] {
        let (w, key) = signed_world(target, agents);
        if revoked {
            revoke(&w);
        }
        let out = w.xt(&["run", "-t", "box", "--", "touch unexpected"]).env("XT_KEY", key).output().unwrap();
        assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
        assert!(text(&out.stderr).contains(reason), "{}", text(&out.stderr));
        assert!(!w.host.join("app.git").exists());
        assert!(book(&w).is_null() || book(&w)["waiting"] == serde_json::json!([]));
    }
}

#[test]
fn signed_worker_has_no_unsigned_fallback_in_either_direction() {
    let (w, key) = signed_world("box", true);
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, cfg.lines().filter(|l| !l.starts_with("worker_device")).collect::<Vec<_>>().join("\n"))
        .unwrap();
    let attempt = || w.xt(&["run", "-t", "box", "--", "touch unexpected"]).env("XT_KEY", &key).output().unwrap();
    let out = attempt();
    assert!(text(&out.stderr).contains("signed ticket"), "{}", text(&out.stderr));
    fs::write(&w.config, cfg).unwrap();
    fs::write(w.host.join("queue.toml"), "slots=1").unwrap();
    let out = attempt();
    assert!(text(&out.stderr).contains("needs [trust]"), "{}", text(&out.stderr));
    assert!(!w.host.join("app.git").exists());
}

#[test]
fn signed_worker_runs_then_rechecks_the_lease_owner_for_every_command() {
    let (w, key) = signed_world("box", true);
    let call = |args: &[&str]| w.xt(args).env("XT_KEY", &key).output().unwrap();
    assert_eq!(ok(call(&["run", "-t", "box", "--need", "cap:signed_worker", "--", "echo signed"])), "signed");
    let lease = ok(call(&["lease", "-t", "box", "--ttl", "1m"]));
    assert_eq!(ok(call(&["exec", &lease, "--", "echo held"])), "held");
    revoke(&w);
    let out = call(&["exec", &lease, "--", "touch unexpected"]);
    assert!(!out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("revoked"), "{}", text(&out.stderr));
    assert!(!w.src(1).join("unexpected").exists());
    ok(call(&["release", &lease]));
    let state = book(&w);
    assert_eq!(state["active"], serde_json::json!({}));
    assert!(!state.to_string().contains(&key));
}

#[test]
fn signed_worker_withdraws_a_waiter_when_only_the_worker_receives_revocation() {
    use std::fs::File;
    let (w, key) = signed_world("box", true);
    fs::create_dir_all(w.host.join("run")).unwrap();
    let busy = File::create(w.host.join("run/1.lock")).unwrap();
    busy.lock().unwrap();
    let mut child =
        client(&w, "state", &["run", "-t", "box", "--", "touch unexpected"]).env("XT_KEY", &key).spawn().unwrap();
    waiting(&w, 1, &mut child);
    let state = book(&w);
    assert_eq!(state["waiting"][0]["request"]["agent"], true);
    assert!(!state.to_string().contains(&key));
    assert!(!state.to_string().contains("unexpected"));
    revoke(&w);
    wait_until("worker rejection", || child.try_wait().unwrap().is_some());
    let out = child.wait_with_output().unwrap();
    assert!(text(&out.stderr).contains("revoked"), "{}", text(&out.stderr));
    assert!(!out.status.success());
    drop(busy);
    assert_eq!(book(&w)["waiting"], serde_json::json!([]));
    assert!(!w.host.join("app.git").exists());
}

#[test]
fn signed_worker_delegates_only_the_terminal_start_to_a_detached_agent_session() {
    let (w, key) = signed_world("box", true);
    let call = |args: &[&str]| w.xt(args).env("XT_KEY", &key).output().unwrap();
    let id = ok(call(&[
        "session",
        "-t",
        "box",
        "--detach",
        "--ttl",
        "30s",
        "--",
        r#"test -z "$XT_KEY" && echo connected > ready; sleep 20"#,
    ]));
    wait_until("signed terminal launch", || w.src(1).join("ready").is_file());
    ok(call(&["release", &id]));
    assert!(!book(&w).to_string().contains(&key));
}

#[test]
fn signed_worker_needs_an_enrolled_caller_and_a_valid_queued_target() {
    let (w, _) = signed_world("box", true);
    let attempt = || {
        client(&w, "unpaired", &["run", "-t", "box", "--timeout", "10s", "--", "touch unexpected"]).output().unwrap()
    };
    let out = attempt();
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("enrolment"), "{}", text(&out.stderr));
    let config = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, config.replace("worker_queue = true", "worker_queue = false")).unwrap();
    let out = attempt();
    assert!(text(&out.stderr).contains("worker_device requires worker_queue"), "{}", text(&out.stderr));
    let pin: Value = serde_json::from_slice(&fs::read(w.state.join("identity/pin.json")).unwrap()).unwrap();
    fs::write(&w.config, config.replace(pin["device"].as_str().unwrap(), &"00".repeat(32))).unwrap();
    let out = attempt();
    assert!(text(&out.stderr).contains("invalid worker_device"), "{}", text(&out.stderr));
    assert!(!w.host.join("app.git").exists());
}

#[test]
fn member_probe_checks_the_worker_roster_even_without_a_job() {
    let (w, _) = signed_world("box", true);
    let probe = || client(&w, "state", &["targets", "--probe", "box"]).env("PATH", "/usr/bin:/bin").output().unwrap();
    let reading: Value = serde_json::from_str(&ok(probe())).unwrap();
    assert_eq!(reading["worker_queue"], serde_json::json!({"waiting":0,"offered":[],"roster_revision":"1"}));
    assert!(!w.host.join("app.git").exists());
    let policy = w.host.join("queue.toml");
    fs::write(&policy, fs::read_to_string(&policy).unwrap().replace("target='box'", "target='other'")).unwrap();
    let refused = probe();
    assert!(!refused.status.success());
    assert!(text(&refused.stderr).contains("worker roster"), "{}", text(&refused.stderr));
    let denied =
        client(&w, "state", &["run", "-t", "box", "--timeout", "10s", "--", "touch unexpected"]).output().unwrap();
    assert_eq!(denied.status.code(), Some(125), "{}", text(&denied.stderr));
    assert!(text(&denied.stderr).contains("worker roster"), "{}", text(&denied.stderr));
    assert!(!w.host.join("app.git").exists());
}
