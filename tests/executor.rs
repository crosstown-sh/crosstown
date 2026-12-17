mod common;

use common::{World, text, wait_until};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

fn world(contract: bool) -> World {
    let program = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-executor.py");
    let w = World::new("");
    let mut cfg = fs::read_to_string(&w.config).unwrap();
    cfg.push_str(&format!(
        r#"
[providers.studio.executor]
account="demo"
runtime="container"
protocol=["/usr/bin/python3","{}","{}"]
env=["STUDIO_AUTH"]
dirty_tree=true
[targets.job]
kind="executor"
{}
offer.size="medium"
max_job_minutes=5
included_minutes=100
slots=1
auto=false
"#,
        program.display(),
        w.root.display(),
        if contract { "" } else { "provider='studio'" }
    ));
    fs::write(&w.config, cfg).unwrap();
    w
}

fn xt(w: &World, args: &[&str]) -> Command {
    let mut cmd = if let Some(dir) = std::env::var_os("XT_TEST_BINS") {
        let mut command = Command::new(Path::new(&dir).join("xt"));
        command
            .args(args)
            .current_dir(&w.repo)
            .env("XT_CONFIG", &w.config)
            .env("XT_STATE_DIR", &w.state)
            .stdin(Stdio::null());
        command
    } else {
        w.xt(args)
    };
    cmd.env("STUDIO_AUTH", "fixture-credential").env("DO_NOT_FORWARD", "no");
    cmd
}
fn task(w: &World, args: &[&str]) -> Command {
    let mut c = xt(w, &["run", "-t", "job"]);
    c.args(args);
    c
}
fn checked(mut c: Command, code: i32) -> Output {
    let out = c.output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{} {}", text(&out.stdout), text(&out.stderr));
    assert!(!text(&out.stderr).contains("fixture-credential"));
    out
}
fn fault(w: &World, mode: &str) {
    fs::write(w.root.join("mode"), mode).unwrap();
}
fn calls(w: &World) -> Vec<String> {
    fs::read_to_string(w.root.join("calls")).unwrap_or_default().lines().map(String::from).collect()
}
fn count(w: &World, op: &str) -> usize {
    calls(w).iter().filter(|s| *s == op).count()
}
fn id(w: &World) -> String {
    fs::read_dir(w.state.join("runs")).unwrap().next().unwrap().unwrap().file_name().into_string().unwrap()
}
fn pending(w: &World) -> usize {
    let out = checked(xt(w, &["usage", "--json"]), 0);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v["pending"].as_array().unwrap().len()
}
fn clean(w: &World) {
    assert_eq!(pending(w), 0);
    assert_eq!(fs::read_to_string(w.root.join("inventory.json")).unwrap(), "{}");
    for run in fs::read_dir(w.state.join("runs")).unwrap() {
        assert!(!run.unwrap().path().join("executor-transfer").exists());
    }
    checked(xt(w, &["sweep", "job"]), 0);
}
#[test]
fn egress_and_runtime_require_real_capabilities_and_exact_host_names() {
    let w = world(false);
    let config = fs::read_to_string(&w.config).unwrap();
    for target in ["box", "here", "job"] {
        for policy in ["runtime='vm'", "runtime='other'", "egress=[]"] {
            let key = format!("[targets.{target}]");
            let cfg = config.replace(&key, &format!("{key}\ntags=['runtime:vm','cap:egress_control']\n{policy}"));
            fs::write(&w.config, cfg).unwrap();
            let failed = checked(xt(&w, &["targets"]), 125);
            assert!(text(&failed.stderr).contains(&format!("target {target}")));
        }
    }
    let enabled = config.replace("dirty_tree=true", "dirty_tree=true\negress_control=true");
    for invalid in [
        "['localhost']",
        "['127.0.0.1']",
        "['*.test.example']",
        "['a.io:443']",
        "['https://a.io']",
        "['a.io','a.io']",
        "['a..io']",
        "['a.io.']",
        "['a-.io']",
        "['A.io']",
        "['::1']",
        "['a.0x01']",
    ] {
        fs::write(&w.config, format!("{enabled}\negress={invalid}")).unwrap();
        let failed = checked(xt(&w, &["targets"]), 125);
        assert!(text(&failed.stderr).contains("egress"), "{invalid}");
    }
    fs::write(&w.config, enabled.replace("\"container\"", "\"host\"")).unwrap();
    checked(xt(&w, &["targets"]), 125);
    fs::write(&w.config, format!("{enabled}\ntags=['cap:egress_control','cap:offline']")).unwrap();
    for need in ["cap:offline", "cap:egress_control"] {
        checked(task(&w, &["--need", need, "--", "true"]), 125);
    }
    assert!(calls(&w).is_empty());
}

fn restricted(w: &World, hosts: &str, runtime: &str) {
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("runtime=\"container\"", &format!("runtime='{runtime}'\negress_control=true"));
    fs::write(&w.config, format!("{cfg}\nruntime='container'\negress={hosts}")).unwrap();
}

#[test]
fn exact_egress_and_offline_policies_reach_submission_and_signed_receipt() {
    for (runtime, hosts) in
        [("container", serde_json::json!(["build.example", "cdn.test.example"])), ("vm", serde_json::json!([]))]
    {
        let w = world(false);
        restricted(&w, &hosts.to_string(), runtime);
        let report = checked(xt(&w, &["targets", "--json"]), 0);
        let data: Value = serde_json::from_slice(&report.stdout).unwrap();
        let t = data["targets"].as_array().unwrap().iter().find(|t| t["name"] == "job").unwrap();
        assert_eq!(t["egress"], hosts);
        assert_eq!(t["minimum_runtime"], "container");
        assert_eq!(t["capabilities"]["runtime"], runtime);
        let offline = hosts.as_array().unwrap().is_empty();
        if !offline {
            checked(task(&w, &["--need", "cap:offline", "--", "true"]), 125);
        } else {
            checked(task(&w, &["--need", "runtime:container", "--", "true"]), 125);
        }
        assert!(calls(&w).is_empty());
        fs::write(w.root.join("capture"), "").unwrap();
        let need = if offline { "cap:offline" } else { "cap:egress_control" };
        checked(task(&w, &["--need", need, "--", "true"]), 0);
        let wire = fs::read_to_string(w.root.join("wire.jsonl")).unwrap();
        for line in wire.lines() {
            let msg: Value = serde_json::from_str(line).unwrap();
            if matches!(msg["operation"].as_str(), Some("list" | "submit")) {
                assert_eq!(msg["egress"], hosts);
            } else {
                assert!(msg.get("egress").is_none());
            }
        }
        let record = checked(xt(&w, &["record", &id(&w)]), 0);
        let data: Value = serde_json::from_slice(&record.stdout).unwrap();
        assert_eq!(data["record"]["provider"]["egress"], hosts);
        assert_eq!(data["record"]["provider"]["egress_confirmed"], true);
        settled_once(&w);
    }
}

#[test]
fn unknown_egress_stops_before_submit_and_never_crosses_to_a_weaker_offer() {
    for mode in ["no-support", "changed-policy", "refused"] {
        let w = world(false);
        restricted(&w, "[]", "vm");
        let cfg = fs::read_to_string(&w.config)
            .unwrap()
            .replace("offer.size=\"medium\"", "offer.size=\"full\"\nfallback_offers=[{size='medium'}]");
        fs::write(&w.config, cfg).unwrap();
        fault(&w, mode);
        let failed = checked(task(&w, &["--", "true"]), 125);
        assert!(text(&failed.stderr).contains("egress"));
        assert_eq!(calls(&w), ["list"]);
        assert_eq!(pending(&w), 0);
    }
}

#[test]
fn unconfirmed_egress_after_submit_holds_the_slot_and_allows_only_recovery() {
    for mode in ["no-ack", "extra-host", "unprotected"] {
        let w = world(false);
        let original = fs::read_to_string(&w.config).unwrap();
        restricted(&w, "[]", "container");
        fault(&w, mode);
        let failed = checked(task(&w, &["--", "true"]), 125);
        assert!(text(&failed.stderr).contains("egress"));
        assert_eq!(count(&w, "collect"), 0);
        assert_eq!(pending(&w), 1);
        // An updated policy for future work must not prevent cleanup.
        fs::write(&w.config, original).unwrap();
        checked(xt(&w, &["cancel", &id(&w)]), 0);
        let record = checked(xt(&w, &["record", &id(&w)]), 0);
        let data: Value = serde_json::from_slice(&record.stdout).unwrap();
        assert_eq!(data["record"]["provider"]["egress"], serde_json::json!([]));
        assert!(data["record"]["provider"].get("egress_confirmed").is_none());
        settled_once(&w);
    }
}

#[test]
fn selected_files_are_the_entire_external_transfer() {
    let w = world(false);
    checked(task(&w, &["--files", "sub", "--", "true"]), 125);
    assert_eq!(count(&w, "submit"), 0);
    let out = checked(task(&w, &["--files", "sub", "--dirty", "--", "test ! -e a.txt && cat sub/s.txt"]), 0);
    assert_eq!(text(&out.stdout), "s1\n");
    assert_eq!(count(&w, "submit"), 1);
    clean(&w);
}

#[test]
fn executor_contract() {
    let w = world(true);
    common::conformance::check(&w, "job", "container", "third_party", |args| task(&w, args));
    assert_eq!(count(&w, "submit"), 2);
    assert_eq!(count(&w, "release"), 2);
    clean(&w);
}

#[test]
fn executor_reports_and_files() {
    let w = world(false);
    let receipt = common::conformance::result_bundle(&w, "job", "provider", |args| task(&w, args));
    assert!(receipt["executor"]["id"].is_string());
    clean(&w);
}

#[test]
fn only_one_submission_and_exit_255_is_a_command_exit() {
    let w = world(false);
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("offer.size=\"medium\"", "offer.size=\"full\"\nfallback_offers=[{size='medium'}]");
    fs::write(&w.config, cfg).unwrap();
    let out = checked(
        task(&w, &["--", "test -z \"$STUDIO_AUTH\" || exit 42; printf 'ok\\000' ; echo warning >&2; exit 255"]),
        255,
    );
    assert_eq!(out.stdout, b"ok\0");
    assert!(text(&out.stderr).contains("warning"));
    assert_eq!(count(&w, "submit"), 1);
    let record = checked(xt(&w, &["record", &id(&w)]), 0);
    let v: Value = serde_json::from_slice(&record.stdout).unwrap();
    assert_eq!(v["record"]["provider"]["executor"]["offer_index"], 1);
    assert_eq!(v["record"]["provider"]["output"]["exit"], 255);
    assert_eq!(v["record"]["charge"]["billed_minutes"], 2.0);
    clean(&w);
}

fn settled_once(w: &World) {
    clean(w);
    assert_eq!(count(w, "submit"), 1);
    let rows: Vec<Value> = fs::read_dir(w.state.join("ledger"))
        .unwrap()
        .flat_map(|entry| {
            fs::read_to_string(entry.unwrap().path())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect::<Vec<Value>>()
        })
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["billed_minutes"], 2.0);
}

#[test]
fn ambiguous_submission_requires_explicit_recovery_at_original_destination() {
    let w = world(false);
    fault(&w, "lost-submit");
    checked(task(&w, &["--", "true"]), 125);
    let run = id(&w);
    assert_eq!(pending(&w), 1);
    checked(xt(&w, &["reconcile", &run]), 1);
    checked(xt(&w, &["sweep", "job"]), 1);
    let config = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, config.replace("demo", "other")).unwrap();
    let before = calls(&w);
    let refusal = checked(xt(&w, &["cancel", &run]), 125);
    assert!(text(&refusal.stderr).contains("destination changed"));
    assert_eq!(calls(&w), before);
    fs::write(&w.config, config).unwrap();
    fault(&w, "wrong-lease");
    checked(xt(&w, &["cancel", &run]), 125);
    assert_eq!(count(&w, "release"), 0);
    assert_eq!(pending(&w), 1);
    fault(&w, "");
    checked(xt(&w, &["cancel", &run]), 0);
    assert_eq!(count(&w, "release"), 1);
    assert_eq!(count(&w, "cancel"), 0);
    settled_once(&w);
}

#[test]
fn sweep_requires_a_matching_terminal_job_even_when_inspection_was_lost() {
    let w = world(false);
    fault(&w, "lost-inspect");
    checked(task(&w, &["--", "echo done"]), 125);
    for mode in ["wrong-id", "wrong-lease"] {
        fault(&w, mode);
        checked(xt(&w, &["sweep", "job"]), 1);
        checked(xt(&w, &["cancel", &id(&w)]), 125);
    }
    assert_eq!(pending(&w), 1);
    assert_eq!(count(&w, "release"), 0);
    fault(&w, "");
    checked(xt(&w, &["reconcile"]), 1);
    checked(xt(&w, &["sweep", "job"]), 0);
    assert_eq!(count(&w, "release"), 1);
    assert_eq!(count(&w, "cancel"), 0);
    settled_once(&w);
}

#[test]
fn a_lost_release_or_disputed_charge_keeps_the_exit_and_reservation() {
    for mode in ["lost-release", "delayed", "overcharge"] {
        let w = world(false);
        fault(&w, mode);
        checked(task(&w, &["--", "exit 23"]), 23);
        assert_eq!(pending(&w), 1);
        if mode == "delayed" {
            fault(&w, "changed-result");
            checked(xt(&w, &["sweep", "job"]), 1);
            assert_eq!(count(&w, "release"), 1);
            fault(&w, "");
            checked(xt(&w, &["reconcile"]), 1);
            checked(xt(&w, &["sweep", "job"]), 0);
            assert_eq!(count(&w, "release"), 2);
        } else if mode == "overcharge" {
            checked(xt(&w, &["reconcile"]), 1);
            assert_eq!(pending(&w), 1);
        }
        fault(&w, "");
        for _ in 0..2 {
            checked(xt(&w, &["reconcile", &id(&w)]), 0);
        }
        let record = checked(xt(&w, &["record", &id(&w)]), 0);
        let r: Value = serde_json::from_slice(&record.stdout).unwrap();
        assert_eq!(r["record"]["exit"], 23);
        settled_once(&w);
    }
}

fn running(w: &World) -> std::process::Child {
    fault(w, "running");
    let child = task(w, &["--", "true"]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    wait_until("executor poll", || count(w, "inspect") > 0);
    child
}

#[test]
fn sweep_does_not_interrupt_an_owned_or_orphaned_job() {
    for orphan in [true, false] {
        let w = world(false);
        let mut owner = running(&w);
        let run = id(&w);
        if orphan {
            owner.kill().unwrap();
            owner.wait().unwrap();
            checked(xt(&w, &["reconcile", &run]), 1);
        }
        checked(xt(&w, &["sweep", "job"]), i32::from(orphan));
        assert_eq!(count(&w, "cancel"), 0);
        assert_eq!(count(&w, "release"), 0);
        if orphan {
            fault(&w, "lost-cancel");
            checked(xt(&w, &["cancel", &run]), 125);
            assert_eq!(pending(&w), 1);
        }
        checked(xt(&w, &["cancel", &run]), 0);
        assert_eq!(owner.wait().unwrap().code(), (!orphan).then_some(130));
        assert_eq!(count(&w, "collect"), 0);
        assert_eq!(count(&w, "cancel"), 1);
        assert_eq!(count(&w, "release"), 1);
        settled_once(&w);
    }
}

#[test]
fn deadline_stops_the_provider_job_once() {
    let w = world(false);
    fault(&w, "running");
    checked(task(&w, &["--timeout", "3s", "--", "true"]), 124);
    assert_eq!(count(&w, "cancel"), 1);
    assert_eq!(count(&w, "release"), 1);
    settled_once(&w);
}

#[test]
fn invalid_or_missing_outputs_are_never_published_or_retried() {
    for mode in ["escape", "extra", "corrupt", "lost-collect"] {
        let w = world(false);
        fault(&w, mode);
        let code = if mode == "lost-collect" { 33 } else { 0 };
        let dest = w.root.join("export");
        let out = checked(
            task(
                &w,
                &[
                    "--fetch",
                    "ok",
                    "--out",
                    dest.to_str().unwrap(),
                    "--",
                    &format!("echo hidden; echo good >ok; exit {code}"),
                ],
            ),
            if code == 0 { 125 } else { code },
        );
        assert!(out.stdout.is_empty());
        assert!(!dest.join("ok").exists());
        assert!(text(&out.stderr).contains("output unavailable"));
        settled_once(&w);
    }
}

#[test]
fn no_workload_credentials_or_paid_fallback() {
    let w = world(false);
    for need in ["trust:own", "cap:live_log", "cap:watchdog"] {
        checked(task(&w, &["--need", need, "--", "true"]), 125);
    }
    checked(task(&w, &["--env", "STUDIO_AUTH", "--", "true"]), 125);
    assert!(calls(&w).is_empty());
    fault(&w, "bad-list");
    checked(task(&w, &["--", "true"]), 125);
    assert_eq!(calls(&w), ["list"]);
    fault(&w, "");
    let cfg = fs::read_to_string(&w.config).unwrap().replace("included_minutes=100", "included_minutes=0");
    fs::write(&w.config, cfg).unwrap();
    checked(task(&w, &["--paid", "always", "--", "true"]), 125);
    assert_eq!(calls(&w), ["list"]);
}

#[test]
fn historical_source_and_new_files_only() {
    let w = world(false);
    let cfg = fs::read_to_string(&w.config).unwrap().replace("dirty_tree=true", "dirty_tree=false");
    fs::write(&w.config, cfg).unwrap();
    fs::write(w.repo.join("a.txt"), "second revision").unwrap();
    common::git(&w.repo, &["commit", "-am", "second"]);
    fs::write(w.repo.join("a.txt"), "working copy").unwrap();
    checked(task(&w, &["--dirty", "--", "true"]), 125);
    assert!(calls(&w).is_empty());
    let dest = w.root.join("output");
    fs::create_dir(&dest).unwrap();
    fs::write(dest.join("report"), "keep").unwrap();
    let mut cmd = task(
        &w,
        &[
            "--ref",
            "HEAD~1",
            "--fetch",
            "report",
            "--out",
            dest.to_str().unwrap(),
            "--",
            "cat ../a.txt; echo overwrite >report",
        ],
    );
    cmd.current_dir(w.repo.join("sub"));
    let out = checked(cmd, 125);
    assert_eq!(out.stdout, b"a1\n");
    assert!(text(&out.stderr).contains("refusing to overwrite"));
    assert_eq!(fs::read_to_string(dest.join("report")).unwrap(), "keep");
    settled_once(&w);
}

#[test]
fn private_destination_is_required_before_upload_and_bound_to_the_submission() {
    for mode in ["public", "unknown-privacy", "unknown-destination"] {
        let w = world(false);
        fault(&w, mode);
        let out = checked(task(&w, &["--", "true"]), 125);
        assert!(text(&out.stderr).contains("destination"));
        assert_eq!(calls(&w), ["list"]);
        assert_eq!(pending(&w), 0);
    }
    let w = world(false);
    fault(&w, "destination-changed");
    checked(task(&w, &["--", "true"]), 125);
    assert_eq!(calls(&w), ["list", "submit"]);
    assert_eq!(pending(&w), 1);
    fault(&w, "");
    checked(xt(&w, &["cancel", &id(&w)]), 0);
    settled_once(&w);
}

#[test]
#[ignore = "requires jj on PATH"]
fn jujutsu_executor_packs_only_the_selected_tree() {
    let mut w = world(false);
    common::jujutsu::init(&mut w, false);
    fs::write(w.repo.join("a.txt"), "changed\n").unwrap();
    let mut cmd = task(&w, &["--dirty", "--", "test ! -e ../.jj && cat ../a.txt && echo $XT_DIRTY"]);
    common::jujutsu::setup(&mut cmd, &w);
    cmd.current_dir(w.repo.join("sub"));
    assert_eq!(checked(cmd, 0).stdout, b"changed\n1\n");
    settled_once(&w);
}

fn mixed_world(job_first: bool) -> World {
    let w = world(false);
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let rental = w.root.join("rental");
    fs::create_dir(&rental).unwrap();
    let spec = format!(
        r#"
[providers.second.machine]
account="test"
protocol=["/usr/bin/python3","{}/fake-machine.py","{}"]
[targets.machine]
kind="external"
provider="second"
max_job_minutes=5
included_minutes={}
work_dir="{}/worker"
ssh=["{}/fake-ssh"]
offer.size="large; echo $(false)"
auto=false
[groups]
mixed=["job","machine"]
"#,
        tests.display(),
        rental.display(),
        if job_first { 50 } else { 150 },
        rental.display(),
        tests.display()
    );
    fs::write(&w.config, fs::read_to_string(&w.config).unwrap() + &spec).unwrap();
    w
}

fn machine_calls(w: &World) -> Vec<String> {
    fs::read_to_string(w.root.join("rental/calls")).unwrap_or_default().lines().map(str::to_owned).collect()
}
fn mixed(w: &World) -> Command {
    xt(w, &["run", "-t", "mixed", "--paid", "never", "--timeout", "2m", "--", "cat a.txt && exit 14"])
}

#[test]
fn grouped_capacity_skips_only_a_fully_refused_provider_in_either_direction() {
    for job_first in [true, false] {
        let w = mixed_world(job_first);
        let (first, second) = if job_first {
            let cfg = fs::read_to_string(&w.config).unwrap().replace("offer.size=\"medium\"", "offer.size=\"full\"");
            fs::write(&w.config, cfg).unwrap();
            ("job", "machine")
        } else {
            fs::write(w.root.join("rental/fault"), "sold-out").unwrap();
            ("machine", "job")
        };
        let out = checked(mixed(&w), 14);
        assert_eq!(text(&out.stdout), "a1\n");
        let record = checked(xt(&w, &["record", &id(&w)]), 0);
        let data: Value = serde_json::from_slice(&record.stdout).unwrap();
        assert_eq!(data["record"]["target"], second);
        assert!(
            data["record"]["placement"]["refused"]
                .as_array()
                .unwrap()
                .contains(&Value::from(format!("{first} has no capacity on any offer")))
        );
        if job_first {
            assert_eq!(calls(&w), ["list"]);
            assert_eq!(machine_calls(&w).iter().filter(|op| *op == "acquire").count(), 1);
        } else {
            assert_eq!(machine_calls(&w), ["list"]);
            assert_eq!(count(&w, "submit"), 1);
        }
        assert_eq!(pending(&w), 0);
    }
}

#[test]
fn grouped_capacity_never_switches_on_uncertainty_or_after_an_intent() {
    for mode in ["public", "bad-list", "lost-submit"] {
        let w = mixed_world(true);
        fault(&w, mode);
        checked(mixed(&w), 125);
        assert!(machine_calls(&w).is_empty());
        assert_eq!(count(&w, "submit"), usize::from(mode == "lost-submit"));
        assert_eq!(
            fs::read_dir(w.state.join("queue"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|f| f.file_name().to_string_lossy().ends_with(".json"))
                .count(),
            0
        );
    }
    let w = mixed_world(false);
    fs::write(w.root.join("rental/fault"), "uncertain").unwrap();
    checked(mixed(&w), 125);
    assert_eq!(machine_calls(&w), ["list"]);
    assert!(calls(&w).is_empty());
}

#[test]
fn grouped_capacity_replans_after_a_hold_without_locking_out_other_commands() {
    let w = mixed_world(true);
    fault(&w, "pause-list");
    let child = mixed(&w).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    wait_until("start provider preflight", || count(&w, "list") == 1);
    checked(xt(&w, &["hold", "job"]), 0);
    checked(xt(&w, &["run", "-t", "here", "--", "true"]), 0);
    fs::write(w.root.join("continue"), "ok").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(14), "{}", text(&out.stderr));
    assert_eq!(calls(&w), ["list"]);
    assert_eq!(machine_calls(&w).iter().filter(|op| *op == "acquire").count(), 1);
}

#[test]
fn grouped_capacity_cannot_spend_the_next_providers_exhausted_allowance() {
    let w = mixed_world(true);
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("offer.size=\"medium\"", "offer.size=\"full\"")
        .replace("included_minutes=50", "included_minutes=0");
    fs::write(&w.config, cfg).unwrap();
    let out = checked(xt(&w, &["run", "-t", "mixed", "--paid", "always", "--timeout", "2m", "--", "true"]), 125);
    assert!(text(&out.stderr).contains("included minutes"));
    assert_eq!(calls(&w), ["list"]);
    assert!(machine_calls(&w).is_empty());
    assert_eq!(pending(&w), 0);
}

fn with_secrets(w: &World, lines: &str) {
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, format!("{cfg}\nprovider_secrets=['NOTE','ALLOWED_TOKEN','PACKAGE_KEY']\n{lines}\n")).unwrap();
}

#[test]
fn provider_secrets_only_request_authorized_names_and_reach_setup() {
    let w = world(false);
    with_secrets(
        &w,
        r#"secrets=['NOTE']
setup='test "${#NOTE}" = 12 && test "${#ALLOWED_TOKEN}" = 19 || exit 19'"#,
    );
    fs::write(w.root.join("capture"), "").unwrap();
    let mut c = task(
        &w,
        &[
            "--need",
            "cap:provider_secrets",
            "--secret",
            "ALLOWED_TOKEN",
            "--secret",
            "NOTE",
            "--",
            "test \"${#ALLOWED_TOKEN}\" = 19 && echo ok",
        ],
    );
    c.env("NOTE", "local-value").env("ALLOWED_TOKEN", "ambient-value");
    assert_eq!(checked(c, 0).stdout, b"ok\n");
    let names = serde_json::json!(["ALLOWED_TOKEN", "NOTE"]);
    let record = checked(xt(&w, &["record", &id(&w)]), 0);
    let data: Value = serde_json::from_slice(&record.stdout).unwrap();
    assert_eq!(data["record"]["provider"]["provider_secrets"], names);
    assert_eq!(data["record"]["provider"]["provider_secrets_confirmed"], true);
    let wire = fs::read_to_string(w.root.join("wire.jsonl")).unwrap();
    for value in ["private-memo", "provider-only-value", "local-value", "ambient-value", "PACKAGE_KEY"] {
        assert!(!wire.contains(value), "unexpected fixture in request: {value}");
        assert!(!text(&record.stdout).contains(value));
    }
    for line in wire.lines() {
        let msg: Value = serde_json::from_str(line).unwrap();
        if matches!(msg["operation"].as_str(), Some("list" | "submit")) {
            assert_eq!(msg["secret_names"], names);
        } else {
            assert!(msg.get("secret_names").is_none());
        }
    }
    settled_once(&w);
}

#[test]
fn provider_secrets_empty_selection_is_enforced() {
    let w = world(false);
    with_secrets(&w, "");
    let mut c = task(&w, &["--", "test -z \"${NOTE+x}${ALLOWED_TOKEN+x}\""]);
    c.env("NOTE", "ambient");
    checked(c, 0);
    let record = checked(xt(&w, &["record", &id(&w)]), 0);
    let data: Value = serde_json::from_slice(&record.stdout).unwrap();
    assert_eq!(data["record"]["provider"]["provider_secrets"], serde_json::json!([]));
    assert_eq!(data["record"]["provider"]["provider_secrets_confirmed"], true);
    settled_once(&w);
}

#[test]
fn provider_secrets_agent_must_hold_each_name() {
    let w = world(false);
    let key = common::agent(&w, &["job"], 0);
    with_secrets(&w, "");
    let agent = |args: &[&str]| {
        let mut c = xt(&w, args);
        c.env("XT_KEY", &key);
        c
    };
    let list = checked(agent(&["targets", "--json"]), 0);
    assert!(!text(&list.stdout).contains("PACKAGE_KEY"));
    for name in ["NOTE", "PACKAGE_KEY", "OTHER"] {
        checked(agent(&["run", "-t", "job", "--secret", name, "--", "true"]), 125);
    }
    assert!(calls(&w).is_empty());
    checked(
        agent(&[
            "run",
            "-t",
            "job",
            "--secret",
            "ALLOWED_TOKEN",
            "--",
            "test \"${#ALLOWED_TOKEN}\" = 19 && test -z \"${NOTE+x}\"",
        ]),
        0,
    );
    let before = calls(&w);
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, format!("{cfg}\nsecrets=['NOTE']")).unwrap();
    checked(agent(&["run", "-t", "job", "--", "true"]), 125);
    assert_eq!(before, calls(&w));
}

#[test]
fn agent_sees_dated_capacity_without_reading_adapter_settings_or_running_checks() {
    use serde_json::json;
    let w = world(false);
    let key = common::agent(&w, &["job"], 0);
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("offer.size=\"medium\"", "offer.size=\"full\"\nfallback_offers=[{size='privatechoice'}]");
    fs::write(&w.config, &cfg).unwrap();
    let mut c = common::mcp::Client::new(xt(&w, &["mcp", "--require-agent"]).env("XT_KEY", &key));
    assert_eq!(c.json("xt_check_connection", json!({"target":"job"}))["status"], "pending_review");
    assert!(calls(&w).is_empty());
    let receipt = checked(xt(&w, &["check-connection", "job", "--json"]), 0);
    let report: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    assert_eq!(report["offer_available"], json!([false, true]));
    let list = c.json("xt_connections", json!({}));
    assert_eq!(list["targets"].as_array().unwrap().len(), 1);
    assert_eq!(list["targets"][0]["last_check"], report);
    assert!(!list.to_string().contains("privatechoice"));
    assert!(!list.to_string().contains("private-runner"));
    fs::write(&w.config, cfg.replace("privatechoice", "anotherchoice")).unwrap();
    assert!(c.json("xt_connections", json!({}))["targets"][0]["last_check"].is_null());
    assert_eq!(calls(&w), ["list", "list"]);
}

#[test]
fn provider_secrets_mcp_rechecks_grants_and_hides_optional_names() {
    use serde_json::json;
    let w = world(false);
    let key = common::agent(&w, &["job"], 0);
    with_secrets(&w, "");
    let mut c = common::mcp::Client::new(xt(&w, &["mcp", "--require-agent"]).env("XT_KEY", &key));
    let listing = c.json("xt_targets", json!({}));
    assert!(listing["targets"][0]["provider_secrets"].is_null());
    let mut args = json!({"target":"job","need":["cap:provider_secrets"],"secret":["NOTE"],"command":["test \"${#ALLOWED_TOKEN}\" = 19 && echo ready"]});
    assert_eq!(c.call("xt_run", args.clone())["exit"], 125);
    assert!(calls(&w).is_empty());
    args["secret"] = json!(["ALLOWED_TOKEN"]);
    assert_eq!(c.ok("xt_run", args.clone()), "ready");
    fs::copy(w.root.join("revoke.json"), w.state.join("identity/roster-00000000000000000002.json")).unwrap();
    assert_eq!(c.call("xt_run", args)["exit"], 125);
    assert_eq!(count(&w, "submit"), 1);
}

#[test]
fn provider_secrets_reject_conflicts_and_ambient_values() {
    let w = world(false);
    let cfg = fs::read_to_string(&w.config).unwrap();
    for line in [
        "provider_secrets=['NOTE','NOTE']",
        "provider_secrets=['XT_KEY']",
        "provider_secrets=['STUDIO_AUTH']",
        "provider_secrets=['HOME']",
        "provider_secrets=['NOTE']\npass_env=['NO*']",
        "provider_secrets=['NOTE']\nenv.NOTE='value'",
        "provider_secrets=[]\nsecrets=['NOTE']",
        "tags=['cap:provider_secrets']",
    ] {
        fs::write(&w.config, format!("{cfg}\n{line}")).unwrap();
        checked(task(&w, &["--need", "cap:provider_secrets", "--", "true"]), 125);
    }
    fs::write(&w.config, format!("{cfg}\n[targets.local]\nkind='local'\nprovider_secrets=['NOTE']")).unwrap();
    checked(xt(&w, &["targets", "--json"]), 125);
    fs::write(&w.config, cfg).unwrap();
    with_secrets(&w, "[groups]\nbuild=['job']");
    checked(xt(&w, &["run", "-t", "build", "--secret", "NOTE", "--", "true"]), 125);
    let mut c = task(&w, &["--env", "NOTE", "--", "true"]);
    c.env("NOTE", "ambient");
    assert!(text(&checked(c, 125).stderr).contains("cannot forward"));
    assert!(calls(&w).is_empty());
}

#[test]
fn provider_secrets_require_preflight_before_snapshot_transfer() {
    for (mode, name) in [("no-vault", "NOTE"), ("other-names", "NOTE"), ("missing", "UNAVAILABLE")] {
        let w = world(false);
        let cfg = fs::read_to_string(&w.config)
            .unwrap()
            .replace("offer.size=\"medium\"", "offer.size=\"full\"\nfallback_offers=[{size='medium'}]");
        fs::write(&w.config, format!("{cfg}\nprovider_secrets=['NOTE','UNAVAILABLE']")).unwrap();
        fault(&w, mode);
        let out = checked(task(&w, &["--secret", name, "--", "true"]), 125);
        assert!(text(&out.stderr).contains("secrets unconfirmed"), "{}", text(&out.stderr));
        assert_eq!(calls(&w), ["list"]);
        assert_eq!(pending(&w), 0);
    }
}

#[test]
fn provider_secrets_ambiguous_submit_requires_recovery_without_replay() {
    for mode in ["no-binding", "other-binding", "unbound", "lost-submit"] {
        let w = world(false);
        let original = fs::read_to_string(&w.config).unwrap();
        with_secrets(&w, "secrets=['NOTE']");
        fault(&w, mode);
        checked(task(&w, &["--", "true"]), 125);
        assert_eq!(pending(&w), 1);
        assert_eq!(count(&w, "collect"), 0);
        fs::write(&w.config, original).unwrap();
        checked(xt(&w, &["cancel", &id(&w)]), 0);
        let record = checked(xt(&w, &["record", &id(&w)]), 0);
        let data: Value = serde_json::from_slice(&record.stdout).unwrap();
        assert_eq!(data["record"]["provider"]["provider_secrets"], serde_json::json!(["NOTE"]));
        assert!(data["record"]["provider"].get("provider_secrets_confirmed").is_none());
        assert_eq!(count(&w, "submit"), 1);
        clean(&w);
    }
}
