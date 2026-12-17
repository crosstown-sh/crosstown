mod common;

use common::{World, text};
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Command, Output},
};

fn world(mode: &str) -> World {
    let w = World::new("");
    let client = w.root.join("client");
    fs::write(&client, include_str!("fake-container.py")).unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o700)).unwrap();
    let config = fs::read_to_string(&w.config).unwrap()
        + &format!(
            r#"
[providers.studio.container]
client="{}"
socket="{}/fixture"
[targets.sandbox]
kind="container"
provider="studio"
arch="arm64"
image="sha256:{}"
runtime="container"
tags=["cap:tty","runtime:vm","sdk=20"]
egress=[]
auto=false
"#,
            client.display(),
            w.root.display(),
            "a".repeat(64)
        );
    fs::write(&w.config, config).unwrap();
    fault(&w, mode);
    w
}
fn fault(w: &World, mode: &str) {
    fs::write(w.root.join("mode"), mode).unwrap();
}
fn count(w: &World, op: &str) -> usize {
    fs::read_to_string(w.root.join("calls")).unwrap_or_default().lines().filter(|s| *s == op).count()
}
fn command(w: &World, args: &[&str]) -> Command {
    if let Some(dir) = std::env::var_os("XT_TEST_BINS") {
        let mut c = Command::new(std::path::Path::new(&dir).join("xt"));
        c.current_dir(&w.repo).env("XT_STATE_DIR", &w.state).env("XT_CONFIG", &w.config).args(args);
        c
    } else {
        w.xt(args)
    }
}
fn xt(w: &World, args: &[&str], code: i32) -> Output {
    let out =
        command(w, args).env("PRIVATE", "fixture-secret").env("DOCKER_HOST", "tcp://invalid:5555").output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{} {}", text(&out.stdout), text(&out.stderr));
    assert!(!text(&out.stderr).contains("fixture-secret"));
    out
}
fn run(w: &World, code: i32) -> Output {
    xt(
        w,
        &[
            "run",
            "-t",
            "sandbox",
            "--need",
            "runtime:container",
            "--need",
            "cap:offline",
            "--env",
            "PRIVATE",
            "--",
            "false",
        ],
        code,
    )
}
fn id(w: &World) -> String {
    fs::read_dir(w.state.join("runs")).unwrap().next().unwrap().unwrap().file_name().into_string().unwrap()
}
fn target(w: &World) -> Value {
    let data: Value = serde_json::from_slice(&xt(w, &["targets", "--json"], 0).stdout).unwrap();
    data["targets"].as_array().unwrap().iter().find(|t| t["name"] == "sandbox").unwrap().clone()
}
fn clean(w: &World) {
    assert!(!w.root.join("engine.json").exists());
    assert!(!w.state.join("runs").join(id(w)).join("sandbox").exists());
    assert_eq!(target(w)["free_slots"], serde_json::json!([1]));
}
#[test]
fn refuses_forged_isolation_and_invalid_settings_before_engine_contact() {
    let w = world("");
    for need in ["cap:tty", "runtime:vm", "cap:multi_exec", "tool:node"] {
        xt(&w, &["run", "-t", "sandbox", "--need", need, "--", "true"], 125);
    }
    let config = fs::read_to_string(&w.config).unwrap();
    for (old, new) in [
        ("egress=[]", "egress=['packages.example']"),
        ("runtime=\"container\"", "runtime='vm'"),
        ("arch=\"arm64\"", "os='macos'"),
        ("arch=\"arm64\"", "cost='other'"),
        ("sha256:", "latest-"),
        ("socket=\"/", "socket=\"tcp://"),
        ("client=\"/", "client=\"relative/"),
    ] {
        let changed = config.replace(old, new);
        assert_ne!(config, changed);
        fs::write(&w.config, changed).unwrap();
        xt(&w, &["targets", "--json"], 125);
    }
    assert_eq!(count(&w, "info"), 0);
}

#[test]
fn lost_creates_or_mismatched_runtime_never_start_a_command() {
    for mode in ["wrong-arch", "wrong-network", "wrong-bind", "lost-create"] {
        let w = world(mode);
        run(&w, 125);
        let created = usize::from(mode != "wrong-arch");
        assert_eq!(count(&w, "create"), created);
        assert_eq!(count(&w, "start"), 0);
        assert_eq!(count(&w, "rm"), created);
        clean(&w);
    }
}

#[test]
fn lost_launch_is_not_a_second_invitation_to_start() {
    let w = world("lost-start");
    run(&w, 125);
    assert_eq!(count(&w, "start"), 1);
    assert_eq!(count(&w, "rm"), 1);
    clean(&w);
}

#[test]
fn changed_engine_identity_or_foreign_claim_cannot_authorize_removal() {
    for mode in ["wrong-id", "wrong-claim", "changed-engine"] {
        let w = world(mode);
        run(&w, 125);
        assert_eq!(count(&w, "start"), 0);
        assert_eq!(target(&w)["free_slots"], serde_json::json!([]));
        xt(&w, &["cancel", &id(&w)], 125);
        xt(&w, &["sweep", "sandbox"], 1);
        assert_eq!(count(&w, "rm"), 0);
        fault(&w, "");
        xt(&w, &["cancel", &id(&w)], 0);
        assert_eq!(count(&w, "rm"), 1);
        clean(&w);
    }
}

#[test]
fn cleanup_recovery_keeps_confirmed_exit_without_relaunch() {
    for mode in ["lost-remove", "cannot-remove", "bad-peak", ""] {
        let w = world(mode);
        let out = run(&w, 17);
        assert_eq!(text(&out.stdout), "trial\n");
        if mode == "cannot-remove" {
            assert_eq!(target(&w)["free_slots"], serde_json::json!([]));
            fault(&w, "");
            xt(&w, &["sweep", "sandbox"], 0);
        }
        clean(&w);
        let record = xt(&w, &["record", &id(&w)], 0);
        let data: Value = serde_json::from_slice(&record.stdout).unwrap();
        let r = &data["record"];
        assert_eq!(r["exit"], 17);
        assert_eq!(r["execution"]["runtime"], "container");
        assert_eq!(r["execution"]["transport"], "unix");
        if mode.is_empty() || mode == "lost-remove" {
            assert_eq!(r["usage"]["peak_bytes"], 10000000);
            assert_eq!(r["usage"]["cpu_us"], 12345);
        } else if mode == "bad-peak" {
            assert!(r["usage"].is_null());
        }
        assert_eq!(r["provider"]["removed"], true);
        assert_eq!(r["provider"]["offline"], true);
        assert!(r["provider"].get("claim").is_none());
        assert!(!text(&record.stdout).contains("fixture-secret"));
        assert_eq!(count(&w, "start"), 1);
    }
}

#[test]
fn timeout_during_creation_never_authorizes_launch() {
    let w = world("slow-create");
    xt(&w, &["run", "-t", "sandbox", "--timeout", "1s", "--no-source", "--", "true"], 124);
    assert_eq!(count(&w, "start"), 0);
    clean(&w);
}

#[test]
fn a_local_cold_test_and_container_cold_test_share_admission() {
    let w = world("");
    let cargo = w.root.join("cargo");
    let gate = w.root.join("gate");
    fs::write(&gate, "").unwrap();
    fs::write(&cargo, "#!/bin/sh\nwhile test -e \"$GATE\"; do sleep 0.05; done\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o700)).unwrap();
    let mut local = command(&w, &["run", "-t", "here", "--timeout", "15s", "--", cargo.to_str().unwrap(), "test"])
        .env("GATE", &gate)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    common::wait_until("host test started", || text(&xt(&w, &["ps"], 0).stdout).contains("running"));
    let mut guest = command(&w, &["run", "-t", "sandbox", "--timeout", "10s", "--", "cargo", "test"])
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    common::wait_until("container queued behind unmeasured host test", || {
        text(&xt(&w, &["ps"], 0).stdout).contains("unmeasured test")
    });
    assert_eq!(count(&w, "create"), 0);
    fs::remove_file(&gate).unwrap();
    assert!(local.wait().unwrap().success());
    assert_eq!(guest.wait().unwrap().code(), Some(17));
    assert_eq!(count(&w, "start"), 1);
}

#[test]
fn output_symlink_cannot_escape_private_checkout() {
    let w = world("link");
    fs::write(w.root.join("private"), "not-an-output").unwrap();
    let out = xt(&w, &["run", "-t", "sandbox", "--fetch", "output", "--", "true"], 17);
    assert!(text(&out.stderr).contains("unsafe file"));
    assert!(!w.repo.join("xt-out").join(id(&w)).join("output").exists());
    clean(&w);
}

fn worker(mode: &str) -> World {
    let w = world(mode);
    let text = fs::read_to_string(&w.config).unwrap();
    let config = text.split("[providers.studio.container]").next().unwrap().replace(
        "[targets.box]",
        &format!("[targets.sandbox]\nruntime='container'\nimage='sha256:{}'\negress=[]\nauto=false", "a".repeat(64)),
    );
    fs::write(&w.config, config).unwrap();
    fs::write(
        w.host.join("container.toml"),
        format!(
            "images=['sha256:{}']\n[engine]\nclient='{}/client'\nsocket='{}/fixture'\n",
            "a".repeat(64),
            w.root.display(),
            w.root.display()
        ),
    )
    .unwrap();
    w
}

#[test]
fn worker_checks_its_own_image_before_accepting_source() {
    let w = worker("");
    let policy = w.host.join("container.toml");
    let original = fs::read_to_string(&policy).unwrap();
    for invalid in [String::new(), original.replace(&"a".repeat(64), &"b".repeat(64))] {
        fs::write(&policy, invalid).unwrap();
        run(&w, 125);
        assert_eq!(count(&w, "info"), 0);
    }
    fs::write(&policy, original).unwrap();
    fault(&w, "wrong-arch");
    run(&w, 125);
    assert!(count(&w, "image") > 0);
    assert_eq!(count(&w, "create"), 0);
    assert!(!w.src(1).exists());
    let bare = w.host.join("app.git");
    if bare.exists() {
        assert_eq!(common::git(&bare, &["rev-list", "--all", "--count"]), "0");
    }
}

#[test]
fn admission_is_not_a_permanent_grant_to_use_an_image() {
    let w = worker("withdraw");
    run(&w, 125);
    assert_eq!(count(&w, "image"), 1);
    assert_eq!(count(&w, "create"), 0);
    assert!(!w.src(1).exists());
    let bare = w.host.join("app.git");
    assert_eq!(common::git(&bare, &["for-each-ref", "refs/heads/xt/"]), "");
}

#[test]
fn worker_rechecks_runtime_after_guest_creation_and_removes_unstarted_guest() {
    let w = worker("tighten-runtime");
    let config = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, config.replace("auto=false", "auto=false\nworker_queue=true")).unwrap();
    fs::write(w.host.join("queue.toml"), "slots=1\nminimum_runtime='container'\n").unwrap();
    run(&w, 125);
    assert_eq!(count(&w, "create"), 1);
    assert_eq!(count(&w, "start"), 0);
    assert_eq!(count(&w, "rm"), 1);
    assert!(!w.root.join("engine.json").exists());
    assert!(!w.host.join(format!("run/guest-1-{}", id(&w))).exists());
}

#[test]
fn worker_container_capabilities_and_attested_results() {
    let w = worker("worker");
    let config = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, config.replace("auto=false", "auto=false\nworker_queue=true")).unwrap();
    fs::write(w.host.join("queue.toml"), "slots=1\nminimum_runtime='container'\n").unwrap();
    let row = target(&w);
    let caps = &row["capabilities"];
    assert_eq!(caps["runtime"], "container");
    let features = caps["features"].as_array().unwrap();
    for allowed in ["worker_queue", "image", "offline", "no_source", "resources"] {
        assert!(features.iter().any(|s| s == allowed), "{row}");
    }
    for invalid in ["tty", "multi_exec", "persistent_cache", "software"] {
        assert!(!features.iter().any(|s| s == invalid));
    }
    let probe: Value = serde_json::from_slice(&xt(&w, &["targets", "--probe", "sandbox"], 0).stdout).unwrap();
    assert!(probe["software"].is_null());
    assert_eq!(probe["worker_queue"]["minimum_runtime"], "container");
    assert!(text(&xt(&w, &["targets"], 0).stdout).contains("worker minimum runtime: container"));
    let result = xt(
        &w,
        &[
            "run",
            "-t",
            "sandbox",
            "--env",
            "PRIVATE",
            "--need",
            "cap:offline",
            "--fetch",
            "worker.*",
            "--artifact",
            "bundle=worker.bin",
            "--out",
            "test-out",
            "--",
            "echo host > forbidden",
        ],
        17,
    );
    assert_eq!(result.stdout, b"trial\n");
    for path in ["fetched/worker.bin", "artifacts/bundle/worker.bin"] {
        assert_eq!(fs::read(w.repo.join("test-out").join(path)).unwrap(), b"worker\0file");
    }
    let usage: Value =
        serde_json::from_slice(&fs::read(w.state.join("runs").join(id(&w)).join("usage.json")).unwrap()).unwrap();
    assert_eq!(usage["image"], row["container_image"]);
    assert_eq!(usage["peak_bytes"], 10_000_000);
    assert_eq!(usage["cpu_us"], 12345);
    assert_eq!(usage["offline"], true);
    assert_eq!(usage["removed"], true);
    assert!(!w.src(1).exists());
    assert_eq!(count(&w, "start"), 1);
    assert_eq!(count(&w, "rm"), 1);
    assert!(!w.host.join(format!("run/guest-1-{}", id(&w))).exists());
    assert!(!w.host.join(format!("run/guest-files-{}.zip", id(&w))).exists());
}

#[test]
fn worker_never_uses_host_checkout_or_retries_after_lost_launch() {
    for mode in ["wrong-network", "lost-start", "lost-create"] {
        let w = worker(mode);
        run(&w, 125);
        assert_eq!(count(&w, "start"), usize::from(mode == "lost-start"));
        assert_eq!(count(&w, "rm"), 1);
        assert!(!w.src(1).exists());
        assert!(!w.host.join(format!("run/guest-1-{}", id(&w))).exists());
    }
}

#[test]
fn worker_reconciles_old_guest_before_reusing_slot() {
    let w = worker("cannot-remove");
    run(&w, 125);
    assert_eq!(count(&w, "start"), 1);
    assert!(w.host.join(format!("run/guest-1-{}/remote.json", id(&w))).exists());
    assert!(w.root.join("engine.json").exists());
    fault(&w, "wrong-claim");
    xt(&w, &["cancel", &id(&w)], 125);
    assert!(w.root.join("engine.json").exists());
    fault(&w, "");
    xt(&w, &["cancel", &id(&w)], 0);
    assert!(!w.root.join("engine.json").exists());
    assert!(!w.host.join(format!("run/guest-1-{}", id(&w))).exists());
    assert_eq!(count(&w, "start"), 1);
}

#[test]
fn worker_guest_requires_offline_pinning_and_native_support() {
    let w = worker("");
    let initial = fs::read_to_string(&w.config).unwrap();
    for (old, new) in [
        ("egress=[]", ""),
        ("egress=[]", "egress=['packages.example']"),
        ("sha256:", "linux-"),
        ("runtime='container'", "runtime='host'"),
        ("auto=false", "secrets=['TEST']"),
        ("auto=false", "cache_key_files=['file']"),
    ] {
        fs::write(&w.config, initial.replace(old, new)).unwrap();
        xt(&w, &["targets", "--json"], 125);
    }
    let legacy = w.root.join("legacy-xtd");
    fs::write(&legacy, "#!/bin/sh\necho \"$2\" >> \"$3/legacy\"\nexit 125\n").unwrap();
    fs::write(&w.config, initial.replace("auto=false", &format!("xtd_path='{}'", legacy.display()))).unwrap();
    run(&w, 125);
    let requests = fs::read_to_string(w.host.join("legacy")).unwrap();
    assert!(requests.lines().all(|s| s == "container-check"), "{requests}");
    assert_eq!(count(&w, "info"), 0);
    assert!(!w.src(1).exists());
}

#[test]
fn worker_fetch_does_not_follow_links_or_replace_existing_output() {
    for mode in ["worker", "link"] {
        let w = worker(mode);
        fs::write(w.root.join("private"), "hidden").unwrap();
        let out = w.repo.join("retrieved");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("worker.bin"), "original").unwrap();
        let wanted = if mode == "worker" { "worker.bin" } else { "output" };
        xt(
            &w,
            &["run", "-t", "sandbox", "--env", "PRIVATE", "--fetch", wanted, "--out", "retrieved", "--", "false"],
            17,
        );
        assert_eq!(fs::read(out.join("worker.bin")).unwrap(), b"original");
        assert!(!out.join("output").exists());
        assert_eq!(count(&w, "start"), 1);
    }
}

fn managed(remote: bool, mode: &str) -> World {
    let w = if remote { worker(mode) } else { world(mode) };
    let manifest = format!("sha256:{}", "b".repeat(64));
    let body = fs::read_to_string(&w.config)
        .unwrap()
        .replace("[targets.sandbox]", &format!("[targets.sandbox]\nimage_manifest='{manifest}'"));
    fs::write(&w.config, body).unwrap();
    let (policy, section) = if remote {
        (w.host.join("container.toml"), "engine")
    } else {
        (w.config.clone(), "providers.studio.container")
    };
    let policy_body = fs::read_to_string(&policy).unwrap()
        + &format!(
            "\n[[{section}.sources]]\nrepository='registry.example/team/runner'\nimage='sha256:{}'\nmanifest='{manifest}'\narch='arm64'\n",
            "a".repeat(64)
        );
    fs::write(policy, policy_body).unwrap();
    w
}

#[test]
fn managed_image_is_fetched_only_on_admitted_runs_and_shared_after_verification() {
    for remote in [false, true] {
        let w = managed(remote, "");
        let row = target(&w);
        assert!(row["capabilities"]["features"].as_array().unwrap().iter().any(|v| v == "managed_image"));
        assert_eq!(count(&w, "image"), 0);
        let probe = xt(&w, &["targets", "--probe", "sandbox"], 0);
        let reading: Value = serde_json::from_slice(&probe.stdout).unwrap();
        assert_eq!(reading["image_cached"], false);
        assert!(!text(&probe.stdout).contains("registry.example"));
        assert_eq!(count(&w, "pull"), 0);
        for pulled in [true, false] {
            assert_eq!(text(&run(&w, 17).stdout), "trial\n");
            assert_eq!(count(&w, "pull"), 1);
            if !remote {
                let before = count(&w, "image");
                assert_eq!(target(&w)["reading"]["image_cached"], true);
                assert_eq!(count(&w, "image"), before);
            }
            let dirs = fs::read_dir(w.state.join("runs")).unwrap();
            let run = dirs
                .map(|d| d.unwrap().file_name().into_string().unwrap())
                .find(|id| {
                    let bytes = fs::read(w.state.join("runs").join(id).join("usage.json")).unwrap();
                    serde_json::from_slice::<Value>(&bytes).unwrap()["image_pulled"] == pulled
                })
                .unwrap();
            let record = xt(&w, &["record", &run], 0);
            assert!(!text(&record.stdout).contains("registry.example"));
            let data: Value = serde_json::from_slice(&record.stdout).unwrap();
            assert_eq!(data["record"]["usage"]["image_manifest"], row["image_manifest"]);
            assert_eq!(data["record"]["usage"]["image"], row["container_image"]);
            let probe = xt(&w, &["targets", "--probe", "sandbox"], 0);
            assert_eq!(serde_json::from_slice::<Value>(&probe.stdout).unwrap()["image_cached"], true);
        }
        assert_eq!(count(&w, "start"), 2);
    }
}

#[test]
fn managed_image_fails_closed_on_ambiguous_cache_wrong_content_or_withdrawal() {
    for remote in [false, true] {
        for mode in ["broken-list", "failed-pull", "withdraw-pull", "wrong-manifest", "wrong-arch"] {
            let w = managed(remote, mode);
            let out = run(&w, 125);
            assert!(!text(&out.stderr).contains("registry.example"));
            assert_eq!(count(&w, "pull"), usize::from(mode != "broken-list"), "{remote} {mode} {}", text(&out.stderr));
            assert_eq!(count(&w, "create"), 0, "{remote} {mode}");
            assert_eq!(count(&w, "start"), 0);
            if remote && w.host.join("app.git").exists() {
                assert_eq!(common::git(&w.host.join("app.git"), &["for-each-ref", "refs/heads/xt/"]), "");
            }
        }
    }
}

#[test]
fn managed_image_rejects_unpinned_or_ambiguous_sources_before_engine_contact() {
    let w = managed(false, "");
    let original = fs::read_to_string(&w.config).unwrap();
    for source in [
        "-v",
        "ubuntu",
        "owner/image",
        "registry.example/repo:latest",
        "registry.example/../escape",
        "https://registry.example/repo",
        "user@registry.example/repo",
        "registry.example:65536/repo",
        "registry.example/run?token=x",
    ] {
        fs::write(&w.config, original.replace("registry.example/team/runner", source)).unwrap();
        xt(&w, &["targets"], 125);
    }
    for changed in [
        original.replace("manifest='sha256:", "manifest='tag:"),
        original.replacen("image_manifest='sha256:b", "image_manifest='sha256:d", 1),
        original.replace("arch='arm64'", "arch='x64'"),
        original.replace("[targets.here]", "[targets.here]\nimage_manifest='tag'"),
    ] {
        fs::write(&w.config, changed).unwrap();
        xt(&w, &["targets"], 125);
    }
    assert_eq!(count(&w, "image"), 0);
}

#[test]
fn managed_image_deadline_stops_the_pull_before_container_creation() {
    for remote in [false, true] {
        let w = managed(remote, "stalled-pull");
        let start = std::time::Instant::now();
        let out = xt(&w, &["run", "-t", "sandbox", "--no-source", "--timeout", "3s", "--", "true"], 124);
        assert_eq!(count(&w, "pull"), 1, "{}", text(&out.stderr));
        assert!(start.elapsed().as_secs() < 18);
        assert_eq!(count(&w, "create"), 0);
        assert!(!w.root.join("cached").exists());
    }
}

#[test]
fn managed_image_placement_prefers_a_warm_cache_before_startup_and_priority() {
    let w = managed(false, "");
    let warm = w.root.join("second");
    fs::create_dir(&warm).unwrap();
    fs::write(warm.join("cached"), "").unwrap();
    let config = fs::read_to_string(&w.config).unwrap();
    let part = &config[config.find("[providers.studio.container]").unwrap()..];
    let new = part.replace("studio", "other").replace("sandbox", "warm").replace("/fixture", "/second/fixture");
    fs::write(&w.config, format!("{config}\n{new}\n[groups]\noptions=['sandbox','warm']\n")).unwrap();
    let out = xt(&w, &["run", "-t", "options", "--no-source", "--need", "cap:managed_image", "--", "true"], 17);
    assert_eq!(text(&out.stdout), "trial\n");
    assert_eq!(count(&w, "pull"), 0);
    let data: Value = serde_json::from_slice(&xt(&w, &["logs", "--placement", &id(&w)], 0).stdout).unwrap();
    assert_eq!(data["decision"]["target"], "warm");
    assert_eq!(data["decision"]["decided_by"], "cached image");
    assert_eq!(data["candidates"]["sandbox"]["reading"]["image_cached"], false);
}

#[test]
fn owner_catalogue_alone_cannot_request_a_pull_and_mismatches_precede_transfer() {
    for remote in [false, true] {
        let w = managed(remote, "");
        let original = fs::read_to_string(&w.config).unwrap();
        let no_pin = original.lines().filter(|l| !l.starts_with("image_manifest=")).collect::<Vec<_>>().join("\n");
        fs::write(&w.config, no_pin).unwrap();
        xt(&w, &["run", "-t", "sandbox", "--need", "cap:managed_image", "--", "true"], 125);
        let body = original.replace("image_manifest='sha256:b", "image_manifest='sha256:f");
        fs::write(&w.config, body).unwrap();
        run(&w, 125);
        assert_eq!(count(&w, "pull"), 0);
        assert_eq!(count(&w, "create"), 0);
        assert!(!w.host.join("app.git").exists());
    }
}
