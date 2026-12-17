mod common;

use std::{fs, os::unix::fs::PermissionsExt, process::Stdio};

use common::{World, text, wait_until};

fn placement(w: &World, id: &str) -> serde_json::Value {
    let out = w.run(&["logs", "--placement", id]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn owner_policy_also_applies_to_explicit_local_commands() {
    check_wait("idle_for=99999d", "idle");
}

#[test]
fn closed_hours_block_local_commands() {
    check_wait(&common::closed_hours().replace('\'', ""), "outside owner hours (UTC)");
}

fn check_wait(rule: &str, expected: &str) {
    let w = World::new("");
    fs::write(&w.config, "").unwrap();
    let added = w.run(&["connect", "local", "--name", "here", "--set", "slots=3", "--set", rule]);
    assert!(added.status.success(), "{}", text(&added.stderr));
    let out = w.run(&["targets", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let local = report["targets"].as_array().unwrap().iter().find(|t| t["name"] == "here").unwrap();
    let reason = local["owner_wait"].as_str().unwrap();
    assert!(reason.contains(expected), "{reason}");
    assert_eq!(local["free_slots"], serde_json::json!([]));
    let mut job = w.xt(&["run", "-t", "here", "--", "touch ran"]).stderr(Stdio::null()).spawn().unwrap();
    wait_until("owner policy", || text(&w.run(&["ps"]).stdout).contains(reason));
    let ps = text(&w.run(&["ps"]).stdout);
    let id = ps.lines().nth(1).unwrap().split_whitespace().next().unwrap();
    assert!(w.run(&["cancel", id]).status.success());
    assert!(!job.wait().unwrap().success());
    assert!(!w.repo.join("ran").exists());
}

#[test]
fn owner_policy_belongs_on_the_machine_and_validates_durations() {
    for malformed in ["08:00-08:00", "25:00-01:00", "9:30-23:00", "09:00-23:00 UTC"] {
        let w = World::new(&format!("hours='{malformed}'"));
        let out = w.run(&["targets"]);
        assert!(!out.status.success() && text(&out.stderr).contains("hours"), "{malformed}");
    }
    let w = World::new("idle_for='forever'");
    let out = w.run(&["targets"]);
    assert!(!out.status.success());
    let config = fs::read_to_string(&w.config).unwrap().replace("idle_for='forever'", "").replacen(
        "slots = 1",
        "on_battery=false\nslots=1",
        1,
    );
    fs::write(&w.config, config).unwrap();
    let out = w.run(&["targets"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("queue.toml"));
}

#[test]
fn classify_is_read_only_and_takes_tool_flags() {
    let w = World::new("");
    for (args, class) in [
        (&["cargo", "test", "--all"][..], "test"),
        (&["npm", "ci"], "pass"),
        (&["npx", "playwright", "test"], "browser"),
        (&["npm", "run", "ci"], "test"),
        (&["tsc", "--noEmit"], "check"),
    ] {
        let out = w.xt(&["classify"]).args(args).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(text(&out.stdout).starts_with(class), "{}", text(&out.stdout));
    }
    assert!(!w.state.exists());
}

#[test]
fn an_impossible_request_is_explained_without_running_or_exposing_the_key() {
    let w = World::new("");
    let token = common::agent(&w, &["here"], 0);
    let out = w
        .xt(&["run", "-t", "here", "--need", "disk:1000000T", "--", "touch ran"])
        .env("XT_KEY", &token)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(!w.repo.join("ran").exists());
    let ps = text(&w.run(&["ps", "--all"]).stdout);
    let id = ps.lines().nth(1).unwrap().split_whitespace().next().unwrap();
    let doc = placement(&w, id);
    assert_eq!(doc["agent"], true);
    assert!(doc["summary"].as_str().unwrap().contains("disk"), "{doc}");
    assert!(doc["candidates"]["here"]["reading"]["total_disk_bytes"].as_u64().unwrap() > 0);
    for name in ["meta.json", "placement.json"] {
        assert!(!fs::read_to_string(w.state.join("runs").join(id).join(name)).unwrap().contains(&token));
    }
}

#[test]
fn learning_opens_a_second_test_slot_but_keeps_the_class_cap() {
    let w = World::new("[defaults]\nsupersede = false");
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("slots = 1\nauto", "slots = { test = 2, build = 1 }\nreserve = { disk = '1M' }\nauto");
    fs::write(&w.config, cfg).unwrap();
    let cargo = w.root.join("cargo");
    let gate = w.root.join("gate");
    fs::write(&cargo, "#!/bin/sh\nwhile test -e \"$GATE\"; do sleep 0.05; done\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
    let start = |verb| {
        w.xt(&["run", "-t", "here", "--timeout", "20s", "--", cargo.to_str().unwrap(), verb])
            .env("GATE", &gate)
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    fs::write(&gate, "").unwrap();
    let mut one = start("test");
    w.wait_for_runs("running", 1);
    let mut two = start("test");
    wait_until("waiting on the unmeasured test", || text(&w.run(&["ps"]).stdout).contains("unmeasured test"));
    fs::remove_file(&gate).unwrap();
    assert!(one.wait().unwrap().success());
    assert!(two.wait().unwrap().success());
    fs::write(&gate, "").unwrap();
    let mut jobs = vec![start("test"), start("test")];
    w.wait_for_runs("running", 2);
    jobs.push(start("test"));
    wait_until("waiting on the class limit", || text(&w.run(&["ps"]).stdout).contains("test slots 2 of 2"));
    jobs.push(start("build"));
    w.wait_for_runs("running", 3);
    let ps = text(&w.run(&["ps"]).stdout);
    let id = ps.lines().find(|s| s.contains("queued")).unwrap().split_whitespace().next().unwrap();
    let doc = placement(&w, id);
    assert_eq!(doc["class"], "test");
    assert!(doc["candidates"]["here"]["learned_peak_bytes"].as_u64().unwrap() > 0);
    fs::remove_file(&gate).unwrap();
    for mut child in jobs {
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn a_required_missing_remote_helper_refuses_instead_of_waiting_forever() {
    let w = World::new("");
    let config = fs::read_to_string(&w.config)
        .unwrap()
        .replace("[targets.box]", &format!("[targets.box]\nxtd_path = '{}/missing'", w.root.display()));
    fs::write(&w.config, config).unwrap();
    let out = w.run(&["run", "-t", "box", "--need", "disk:1M", "--", "true"]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("xtd_path"), "{}", text(&out.stderr));
    let out = w.run(&["targets", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let target = &report["targets"][0];
    assert_eq!(target["name"], "box");
    assert_eq!(target["probe_failure"]["reason"], "helper_unavailable");
    assert_eq!(target["free_slots"], serde_json::json!([]));
    assert!(!text(&out.stdout).contains("/missing"));
}

#[test]
fn prefers_the_exact_lockfile_in_a_free_slot_locally_and_over_ssh() {
    for target in ["here", "box"] {
        let w = World::new("");
        let cfg = fs::read_to_string(&w.config).unwrap().replace("slots = 1", "slots = 2\ncache_key_files = ['a.txt']");
        fs::write(&w.config, cfg).unwrap();
        let gate = w.root.join("gate");
        fs::write(&gate, "").unwrap();
        let first = w
            .xt(&[
                "run",
                "-t",
                target,
                "--timeout",
                "15s",
                "--",
                &format!("echo ready; while test -f '{}' ; do sleep .05; done; echo $XT_SLOT", gate.display()),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        w.wait_for_runs("running", 1);
        fs::write(w.repo.join("a.txt"), "other dependencies\n").unwrap();
        let slot = || {
            let out = w.run(&["run", "-t", target, "--", "echo $XT_SLOT"]);
            assert!(out.status.success(), "{}", text(&out.stderr));
            text(&out.stdout)
        };
        assert_eq!(slot(), "2\n");
        fs::remove_file(gate).unwrap();
        let out = first.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "ready\n1\n");
        let report = w.run(&["targets", "--probe", target]);
        let report: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
        let keys =
            report["slots"].as_array().unwrap().iter().map(|s| s["cache_key"].as_str().unwrap()).collect::<Vec<_>>();
        assert_ne!(keys[0], keys[1], "{report}");
        assert_eq!(slot(), "2\n", "{target}");
        fs::write(w.repo.join("a.txt"), "a1\n").unwrap();
        assert_eq!(slot(), "1\n", "{target}");
    }
}

#[test]
fn a_fresh_client_can_see_a_matching_cache_on_another_machine() {
    let other = warmed_targets();
    let w = &other;
    let run = |target: &str, state: &std::path::Path| {
        let out = w.xt(&["run", "-t", target, "--", "echo $XT_TARGET"]).env("XT_STATE_DIR", state).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        text(&out.stdout)
    };
    assert_eq!(run("box", &w.state), "box\n");
    fs::write(w.repo.join("a.txt"), "new deps\n").unwrap();
    assert_eq!(run("second", &w.state), "second\n");
    let fresh = w.root.join("other-client");
    assert_eq!(run("auto", &fresh), "second\n");
    let entry = fs::read_dir(fresh.join("runs")).unwrap().next().unwrap().unwrap();
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(entry.path().join("placement.json")).unwrap()).unwrap();
    assert_eq!(record["decision"]["decided_by"], "cache key", "{record}");
    assert_eq!(record["candidates"]["box"]["exact_cache_available"], false);
    assert_eq!(record["candidates"]["second"]["exact_cache_available"], true);
}

fn warmed_targets() -> World {
    let w = World::new("");
    let cfg =
        fs::read_to_string(&w.config).unwrap().replace("[targets.box]", "[targets.box]\ncache_key_files = ['a.txt']");
    let second = cfg
        .split("[targets.here]")
        .next()
        .unwrap()
        .replace("[targets.box]", "[targets.second]")
        .replace(w.host.to_str().unwrap(), w.root.join("second").to_str().unwrap());
    fs::write(&w.config, format!("{cfg}\n{second}")).unwrap();
    w
}
