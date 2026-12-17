mod common;
use common::{World, text};
use serde_json::Value;
use std::fs;

fn pilot() -> World {
    let w = World::new("");
    let id = format!("sha256:{}", "b".repeat(64));
    fs::write(
        &w.config,
        format!(
            r#"
[providers.lab]
tags=["site=west"]
[providers.lab.vm]
engine="qemu-kvm"
client="/no-private-vmm"
[[providers.lab.vm.images]]
id="{id}"
disk="/private-base-image.raw"
disk_bytes=8589934592
cpus=2
memory_mib=1024
[targets.guest]
kind="vm"
provider="lab"
image="{id}"
egress=[]
slots=1
runtime="vm"
tags=["tooling=custom"]
[targets.here]
kind="local"
tags=["runtime:vm"]
"#
        ),
    )
    .unwrap();
    w
}

#[test]
fn reports_only_the_selected_guest_and_never_launches_on_the_host() {
    let w = pilot();
    let output = w.run(&["targets", "--json"]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let bytes = text(&output.stdout);
    assert!(!bytes.contains("private-base") && !bytes.contains("no-private-vmm"));
    let targets: Value = serde_json::from_str(&bytes).unwrap();
    let guest = &targets["targets"][0];
    assert_eq!(guest["kind"], "vm");
    assert_eq!(guest["free_slots"], serde_json::json!([]));
    assert_eq!(guest["vm_image"]["memory_mib"], 1024);
    assert_eq!(guest["vm_image"]["disk_bytes"], 8589934592u64);
    assert_eq!(guest["capabilities"]["delivery"], "sandbox");
    assert_eq!(guest["capabilities"]["runtime"], "vm");
    assert_eq!(targets["targets"][1]["capabilities"]["runtime"], "host");
    let list = w.run(&["targets"]);
    assert!(text(&list.stdout).contains("offline VM"));
    assert!(text(&list.stdout).contains("VM availability unknown"));
    let probe = w.run(&["targets", "--probe", "guest"]);
    assert!(!probe.status.success());
    let marker = w.root.join("must-not-run");
    for selection in [["-t", "guest"], ["--need", "runtime:vm"]] {
        let out = w.run(&[
            "run",
            selection[0],
            selection[1],
            "--no-source",
            "--timeout",
            "5s",
            "--",
            &format!("touch '{}'", marker.display()),
        ]);
        assert!(!marker.exists());
        assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
        assert!(!text(&out.stderr).contains("timed out"), "{}", text(&out.stderr));
    }
}

#[test]
fn native_worker_requires_its_own_policy_before_sending_source() {
    let w = World::new("");
    let image = format!("sha256:{}", "a".repeat(64));
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("arch = \"arm64\"", &format!("runtime='vm'\nworker_queue=true\nimage='{image}'\negress=[]"));
    fs::write(&w.config, &cfg).unwrap();
    fs::write(w.host.join("queue.toml"), "slots=1\nminimum_runtime='vm'\n").unwrap();
    let output = w.run(&["targets", "--json"]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let targets: Value = serde_json::from_slice(&output.stdout).unwrap();
    let guest = &targets["targets"][0];
    assert_eq!(guest["capabilities"]["runtime"], "vm");
    assert_eq!(guest["worker_vm_image"], image);
    let features = guest["capabilities"]["features"].as_array().unwrap();
    for denied in ["sessions", "ports", "multi_exec", "tty", "persistent_cache", "software"] {
        assert!(features.iter().all(|f| f != denied));
    }
    assert_eq!(guest["free_slots"], serde_json::json!([]));
    let marker = w.root.join("must-not-run");
    let probe = w.run(&["targets", "--probe", "box"]);
    assert!(!probe.status.success());
    assert!(text(&probe.stderr).contains("vm.toml"), "{}", text(&probe.stderr));
    fs::write(w.host.join("vm.toml"), include_str!("../examples/vm/provider.toml")).unwrap();
    let out = w.run(&["run", "-t", "box", "--timeout", "5s", "--", &format!("touch '{}'", marker.display())]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains("timed out"), "{}", text(&out.stderr));
    assert!(!marker.exists() && !w.src(1).exists() && !w.host.join("app.git").exists());
    for bad in [
        cfg.replace("worker_queue=true", "worker_queue=false"),
        cfg.replace("egress=[]", "egress=['example.org']"),
        cfg.replace("runtime='vm'", "runtime='vm'\narch='arm64'"),
        cfg.replace(&image, "latest"),
        cfg.replace("egress=[]", "egress=[]\ncache_key_files=['key']"),
    ] {
        fs::write(&w.config, bad).unwrap();
        assert!(!w.run(&["targets", "--json"]).status.success());
    }
}

use common::lending::lending_lab;

#[test]
fn confirmed_handback_requeues_the_same_snapshot_once_with_a_new_id() {
    let w = lending_lab("once");
    let out = w.run(&["run", "-t", "lab", "--timeout", "30s", "--retry-preempted", "--", "cat a.txt"]);
    assert_eq!(out.status.code(), Some(17), "{}", text(&out.stderr));
    let runs = fs::read_to_string(w.root.join("ran")).unwrap();
    let ids = runs.lines().collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    let read = |path| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
    let record = |id: &str| read(w.state.join("runs").join(id).join("record.json"))["record"].clone();
    let first = record(ids[0]);
    let second = record(ids[1]);
    assert_eq!(first["state"], "preempted");
    assert_eq!(first["retry_preempted"], true);
    assert_eq!(second["retry_of"], ids[0]);
    assert_ne!(first["target"], second["target"]);
    assert_eq!(second["state"], "done");
    assert_eq!(second["exit"], 17);
    let input = |id: &str| read(w.root.join(format!("{id}.json")));
    let (a, b) = (input(ids[0]), input(ids[1]));
    assert_eq!(a["commit"], b["commit"]);
    assert!(a["commit"].as_str().unwrap().len() >= 40);
    assert_eq!(a["command"], b["command"]);
    assert!(b["timeout_ms"].as_u64().unwrap() < a["timeout_ms"].as_u64().unwrap());
    assert_eq!(fs::read_to_string(w.repo.join("a.txt")).unwrap(), "changed\n");
    for id in ids {
        assert_eq!(text(&w.run(&["logs", id]).stdout), format!("output {id}\n"));
    }
}

#[test]
fn only_an_opted_in_confirmed_handback_requeues_and_never_twice() {
    for (mode, consent, expected, count) in [
        ("once", false, "preempted", 1),
        ("normal", true, "done", 1),
        // An untrusted receipt leaves the slot reserved for reconciliation.
        ("malformed", true, "running", 1),
        ("twice", true, "preempted", 2),
    ] {
        let w = lending_lab(mode);
        let mut args = vec!["run", "-t", "lab", "--timeout", "20s"];
        if consent {
            args.push("--retry-preempted");
        }
        args.extend(["--", "true"]);
        let output = w.run(&args);
        assert_eq!(output.status.code(), Some(125), "{mode}: {}", text(&output.stderr));
        let runs = fs::read_to_string(w.root.join("ran")).unwrap();
        assert_eq!(runs.lines().count(), count, "{mode}");
        let last = runs.lines().last().unwrap();
        let info: Value =
            serde_json::from_slice(&fs::read(w.state.join("runs").join(last).join("meta.json")).unwrap()).unwrap();
        assert_eq!(info["state"], expected, "{mode}: {}", text(&output.stderr));
        if mode == "malformed" {
            assert!(text(&output.stderr).contains("worker cleanup pending"));
            assert!(
                fs::read_to_string(w.state.join("runs").join(last).join("remote.json")).unwrap().contains("Unresolved")
            );
            assert!(!w.state.join("runs").join(last).join("record.json").exists());
        }
    }
}

#[test]
fn a_specific_destination_stays_pinned_after_preemption() {
    let w = lending_lab("once");
    let output = w.run(&["run", "-t", "one", "--timeout", "20s", "--retry-preempted", "--", "true"]);
    assert_eq!(output.status.code(), Some(125));
    assert!(text(&output.stderr).contains("No other eligible VM"), "{}", text(&output.stderr));
    assert_eq!(fs::read_to_string(w.root.join("ran")).unwrap().lines().count(), 1);
}

#[test]
fn mcp_run_requires_boolean_consent_and_returns_the_second_exit() {
    let w = lending_lab("once");
    let mut c = common::mcp::Client::new(&mut w.xt(&["mcp"]));
    let reply =
        c.call("xt_run", serde_json::json!({"target":"lab","command":["true"],"retry_preempted":true,"timeout":"20s"}));
    assert_eq!(reply["exit"], 17, "{reply}");
    assert_eq!(fs::read_to_string(w.root.join("ran")).unwrap().lines().count(), 2);
}
