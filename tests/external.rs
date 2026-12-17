mod common;
use common::{World, text};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

fn world(cli: bool, contract: bool) -> World {
    let w = World::new("");
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let root = w.root.display();
    let program = format!(r#""/usr/bin/python3","{}/fake-machine.py","{root}""#, tests.display());
    let provider = if cli {
        format!(
            r#"[providers.studio.machine.cli]
create=[{program},"create","{{account}}","{{name}}","{{lease}}","{{expires_at}}","{{offer.size}}"]
list=[{program},"list","{{account}}"]
delete=[{program},"delete","{{account}}","{{id}}"]
items="/machines"
created="/machine"
name="/name"
account="/account"
lease="/lease"
id="/id"
address="/address""#
        )
    } else {
        format!("protocol=[{program}]")
    };
    let spec = format!(
        r#"
[providers.studio.machine]
account="test"
dirty_tree=true
{provider}

[targets.rental]
kind="external"
{}
work_dir="{root}/rental"
user="builder"
ssh=["{}/fake-ssh"]
max_job_minutes=10
included_minutes=20
offer.size="large; echo $(false)"
auto=false
"#,
        if contract { "" } else { "provider='studio'" },
        tests.display()
    );
    let mut cfg = fs::read_to_string(&w.config).unwrap();
    cfg.push_str(&spec);
    fs::write(&w.config, cfg).unwrap();
    w
}

fn client(w: &World, args: &[&str]) -> Command {
    if let Some(dir) = std::env::var_os("XT_TEST_BINS") {
        let mut c = Command::new(Path::new(&dir).join("xt"));
        c.current_dir(&w.repo)
            .env("XT_STATE_DIR", &w.state)
            .env("XT_CONFIG", &w.config)
            .args(args)
            .stdin(Stdio::null());
        c
    } else {
        w.xt(args)
    }
}

fn command(w: &World, args: &[&str]) -> Command {
    let mut c = client(w, &["run", "-t", "rental"]);
    c.args(args).env("SHOULD_NOT_LEAK", "private");
    c
}

fn run(w: &World, code: i32, args: &[&str]) -> Output {
    let out = command(w, args).output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
    out
}
fn calls(w: &World) -> Vec<String> {
    fs::read_to_string(w.root.join("calls")).unwrap_or_default().lines().map(String::from).collect()
}
fn fault(w: &World, mode: &str) {
    fs::write(w.root.join("fault"), mode).unwrap();
}
fn resources(w: &World) -> Value {
    serde_json::from_slice(&fs::read(w.root.join("resources.json")).unwrap()).unwrap()
}
fn id(w: &World) -> String {
    fs::read_dir(w.state.join("runs")).unwrap().next().unwrap().unwrap().file_name().to_str().unwrap().to_owned()
}
fn free(w: &World) -> usize {
    let out = client(w, &["targets", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v["targets"].as_array().unwrap().iter().find(|t| t["name"] == "rental").unwrap()["free_slots"]
        .as_array()
        .unwrap()
        .len()
}
fn check(w: &World, code: i32, args: &[&str]) -> Output {
    let out = client(w, args).output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{} {}", text(&out.stdout), text(&out.stderr));
    out
}
fn ledger(w: &World) -> Vec<Value> {
    let mut rows = vec![];
    if let Ok(files) = fs::read_dir(w.state.join("ledger")) {
        for file in files.flatten() {
            for line in fs::read_to_string(file.path()).unwrap().lines() {
                rows.push(serde_json::from_str(line).unwrap());
            }
        }
    }
    rows
}

// Intercept just the read-only startup probe. A marker lets the fake
// provider change its listing while the SSH connection is in progress.
fn ssh_probe(w: &World, action: &str, platform: &str) {
    use std::os::unix::fs::PermissionsExt;
    let wrapper = w.root.join("test-ssh");
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
[ -z "${{CLOUD_ACCESS:-}}" ] || exit 78
case "$*" in
  *StrictHostKeyChecking=yes*ControlPath=none*ForwardAgent=no*ClearAllForwardings=yes*) ;;
  *) exit 77 ;;
esac
case "$*" in
  *uname*-sm*)
    marker='{}/probed'
    echo probe >> "$marker"
    {action}
    ;;
esac
exec '{}/fake-ssh' "$@"
"#,
            w.root.display(),
            tests.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace(&format!("{}/fake-ssh", tests.display()), wrapper.to_str().unwrap())
        .replace("user=\"builder\"", &format!("user=\"builder\"\n{platform}"));
    fs::write(&w.config, cfg).unwrap();
}

#[test]
fn no_source_uses_installed_files_on_both_machine_adapters() {
    for cli in [false, true] {
        let w = world(cli, false);
        let work = w.root.join("rental/machine/s1/machine");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("preinstalled"), "image").unwrap();
        fs::write(w.repo.join(".env"), "local only").unwrap();
        let out = run(
            &w,
            0,
            &["--no-source", "--need", "cap:no_source", "--", "test ! -e a.txt && test ! -e .env && cat preinstalled"],
        );
        assert_eq!(text(&out.stdout), "image");
        assert!(!w.root.join("rental/machine.git").exists());
        assert_eq!(resources(&w), serde_json::json!({}));
        assert_eq!(ledger(&w).len(), 1);
    }
}

#[test]
fn adapter_credentials_are_removed_from_ssh_and_git_transport() {
    let w = world(false, false);
    ssh_probe(&w, ":", "");
    let cfg =
        fs::read_to_string(&w.config).unwrap().replace("dirty_tree=true", "dirty_tree=true\nenv=['CLOUD_ACCESS']");
    fs::write(&w.config, cfg).unwrap();
    let out = command(&w, &["--", "echo ok"]).env("CLOUD_ACCESS", "synthetic-key").output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "ok\n");
    assert_eq!(resources(&w), serde_json::json!({}));
}

#[test]
fn booting_sshd_retries_only_the_probe() {
    let w = world(false, false);
    ssh_probe(&w, r#"if [ "$(wc -l < "$marker")" -eq 1 ]; then exit 255; fi"#, "");
    let out = run(&w, 0, &["--", "echo ran"]);
    assert_eq!(text(&out.stdout), "ran\n");
    assert_eq!(fs::read_to_string(w.root.join("probed")).unwrap(), "probe\nprobe\n");
    let signed: Value = serde_json::from_slice(&check(&w, 0, &["record", &id(&w)]).stdout).unwrap();
    let millis = signed["record"]["startup_ms"].as_u64().unwrap();
    assert!(millis > 0);
    let startup = || {
        let data: Value = serde_json::from_slice(&check(&w, 0, &["targets", "--json"]).stdout).unwrap();
        data["targets"].as_array().unwrap().iter().find(|t| t["name"] == "rental").unwrap()["startup"].clone()
    };
    assert_eq!(startup()["samples"], 1);
    assert_eq!(startup()["seconds"], millis.div_ceil(1000));
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, cfg.replace("large; echo", "small; echo")).unwrap();
    assert!(startup().is_null());
    for op in ["acquire", "release"] {
        assert_eq!(calls(&w).iter().filter(|c| *c == op).count(), 1);
    }
}

#[test]
fn platform_mismatch_releases_before_upload_even_with_explicit_helper() {
    for (output, error) in
        [("Darwin arm64", "OS differs"), ("Linux x86_64", "architecture differs"), ("garbage", "invalid SSH platform")]
    {
        let w = world(true, false);
        ssh_probe(&w, &format!("echo '{output}'; exit 0"), "os='linux'\narch='arm64'\nxtd_path='/never-read'");
        let out = run(&w, 125, &["--", "echo never"]);
        assert!(text(&out.stderr).contains(error), "{}", text(&out.stderr));
        assert!(!w.root.join("rental").exists());
        assert_eq!(resources(&w), serde_json::json!({}));
        assert_eq!(free(&w), 1);
    }
}

#[test]
fn address_change_during_probe_stops_before_delivery_and_releases_original_id() {
    let w = world(false, false);
    fault(&w, "new-address");
    ssh_probe(&w, ":", "");
    let out = run(&w, 125, &["--", "echo never"]);
    assert!(text(&out.stderr).contains("address changed"), "{}", text(&out.stderr));
    assert!(!w.root.join("rental").exists());
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(free(&w), 1);
}

#[test]
fn identity_change_during_probe_stops_before_delivery_or_deletion() {
    let w = world(true, false);
    fault(&w, "new-id");
    ssh_probe(&w, ":", "");
    run(&w, 125, &["--", "echo never"]);
    assert!(w.root.join("probed").exists());
    assert!(!w.root.join("rental").exists());
    assert!(!calls(&w).iter().any(|op| op == "delete"));
    assert_eq!(free(&w), 0);
    assert!(ledger(&w).is_empty());
}

#[test]
fn cancelling_during_boot_releases_exactly_once() {
    let w = world(false, false);
    ssh_probe(&w, "exit 255", "");
    let child = command(&w, &["--", "echo never"]).stderr(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    common::wait_until("probing SSH", || w.root.join("probed").exists());
    let observed = check(&w, 0, &["sweep", "rental"]);
    assert!(text(&observed.stdout).contains(": active"));
    assert!(!calls(&w).iter().any(|op| op == "release"));
    check(&w, 0, &["cancel", &id(&w)]);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out.stderr));
    assert!(!w.root.join("rental").exists());
    assert_eq!(calls(&w).iter().filter(|op| *op == "release").count(), 1);
    assert_eq!(free(&w), 1);
}

#[test]
fn concurrent_sweeps_of_a_dead_owner_during_boot_release_and_charge_once() {
    let w = fallback_world(true);
    ssh_probe(&w, "exit 255", "");
    let mut child = command(&w, &["--", "echo never"]).stderr(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
    common::wait_until("probing SSH", || w.root.join("probed").exists());
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(free(&w), 0);
    let sweep = || w.xt(&["sweep", "rental"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let (one, two) = (sweep(), sweep());
    let a = one.wait_with_output().unwrap();
    let b = two.wait_with_output().unwrap();
    assert!(a.status.success() || b.status.success(), "{} {}", text(&a.stderr), text(&b.stderr));
    check(&w, 0, &["sweep", "rental"]);
    assert_eq!(calls(&w).iter().filter(|op| *op == "delete").count(), 1);
    assert_eq!(ledger(&w).len(), 1);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(free(&w), 1);
    assert!(!w.root.join("rental").exists());
}

fn fallback_world(cli: bool) -> World {
    let w = world(cli, false);
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace(
            r#"offer.size="large; echo $(false)""#,
            r#"offer.size="full"
fallback_offers=[{size="large; echo $(false)"},{size="spare"}]"#,
        )
        .replace(
            r#""list","{account}"]"#,
            r#""list","{account}","{offer.size}"]
available="/can_create""#,
        );
    fs::write(&w.config, cfg).unwrap();
    w
}

#[test]
fn explicit_preflight_refusal_uses_next_offer_and_records_the_choice() {
    for cli in [false, true] {
        let w = fallback_world(cli);
        let out = run(&w, 0, &["--", "echo once"]);
        assert_eq!(text(&out.stdout), "once\n");
        let ops = calls(&w);
        assert_eq!(&ops[0..2], ["list", "list"]);
        assert_eq!(ops.iter().filter(|s| matches!(s.as_str(), "create" | "acquire")).count(), 1);
        let offered = fs::read_to_string(w.root.join("offers")).unwrap();
        assert_eq!(offered.lines().next(), Some("full"));
        assert!(offered.lines().skip(1).all(|s| s == "large; echo $(false)"));
        let signed = check(&w, 0, &["record", &id(&w)]);
        let v: Value = serde_json::from_slice(&signed.stdout).unwrap();
        let provider = &v["record"]["provider"];
        assert_eq!(provider["unavailable_offers"], serde_json::json!([0]));
        assert_eq!(provider["machine"]["offer_index"], 1);
        assert_eq!(ledger(&w).len(), 1);
        assert_eq!(free(&w), 1);
    }
}

#[test]
fn inventory_distinguishes_missing_capacity_from_a_refusal_and_discards_partial_answers() {
    let single = world(true, false);
    let receipt = check(&single, 0, &["check-connection", "rental", "--json"]);
    let info: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    assert_eq!(info["offer_available"], serde_json::json!([null]));
    assert_eq!(calls(&single), ["list"]);
    let w = fallback_world(false);
    let args = ["check-connection", "rental", "--json"];
    let checked: Value = serde_json::from_slice(&check(&w, 0, &args).stdout).unwrap();
    assert_eq!(checked["offer_available"], serde_json::json!([false, true, true]));
    fault(&w, "uncertain");
    let failed: Value = serde_json::from_slice(&check(&w, 1, &args).stdout).unwrap();
    assert_eq!(failed["passed"], false);
    assert!(failed.get("offer_available").is_none());
    assert_eq!(calls(&w), ["list"; 4]);
    assert!(!text(&check(&w, 0, &["connections", "--json"]).stdout).contains("offer_available"));
}

#[test]
fn a_single_offer_honours_an_explicit_capacity_refusal() {
    let w = world(false, false);
    fault(&w, "sold-out");
    run(&w, 125, &["--", "echo never"]);
    assert_eq!(calls(&w), ["list"]);
    assert_eq!(free(&w), 1);
}

#[test]
fn exhausted_or_uncertain_capacity_never_starts_a_machine() {
    for (mode, count) in [("sold-out", 3), ("uncertain", 1)] {
        let w = fallback_world(false);
        fault(&w, mode);
        run(&w, 125, &["--", "echo never"]);
        assert_eq!(calls(&w), vec!["list"; count]);
        assert_eq!(free(&w), 1);
        assert!(ledger(&w).iter().all(|r| r["billed_minutes"] == 0.0));
        if count == 3 {
            let signed = check(&w, 0, &["record", &id(&w)]);
            let v: Value = serde_json::from_slice(&signed.stdout).unwrap();
            assert_eq!(v["record"]["provider"]["unavailable_offers"], serde_json::json!([0, 1, 2]));
        }
    }
}

#[test]
fn lost_create_on_second_offer_holds_only_that_claim_for_recovery() {
    let w = fallback_world(false);
    fault(&w, "lost-create");
    run(&w, 125, &["--", "echo never"]);
    assert_eq!(calls(&w), ["list", "list", "acquire"]);
    assert_eq!(free(&w), 0);
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, cfg.replace("spare", "elsewhere")).unwrap();
    check(&w, 125, &["cancel", &id(&w)]);
    assert_eq!(calls(&w), ["list", "list", "acquire"]);
    fs::write(&w.config, cfg).unwrap();
    check(&w, 0, &["cancel", &id(&w)]);
    assert_eq!(free(&w), 1);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(ledger(&w).len(), 1);
}

#[test]
fn fallback_cli_requires_unambiguous_capacity_for_each_variant() {
    let w = fallback_world(true);
    let cfg = fs::read_to_string(&w.config).unwrap();
    for invalid in [
        cfg.replace(r#"available="/can_create""#, ""),
        cfg.replace(r#""list","{account}","{offer.size}""#, r#""list","{account}""#),
        cfg.replace(r#"size="spare""#, r#"region="west""#),
        cfg.replace("spare", "full"),
    ] {
        fs::write(&w.config, invalid).unwrap();
        run(&w, 125, &["--", "true"]);
    }
    assert!(calls(&w).is_empty());
}

fn worker_binary() -> std::path::PathBuf {
    std::env::var_os("XT_TEST_BINS")
        .map(|dir| Path::new(&dir).join("xtd"))
        .unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_xtd")).into())
}

fn guarded(cli: bool) -> World {
    let w = world(cli, false);
    fs::create_dir(w.root.join("guard")).unwrap();
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace(
            "dirty_tree=true",
            &format!(
                "dirty_tree=true\nwatchdog={{xtd='{}',socket='{}/guard/beat'}}",
                worker_binary().display(),
                w.root.display()
            ),
        )
        .replace("max_job_minutes=10", "max_job_minutes=10\nlease_ttl='6s'\nuptime_max='12m'")
        .replace(r#""{offer.size}"]"#, r#""{offer.size}","{watchdog}"]"#);
    fs::write(&w.config, cfg).unwrap();
    w
}

struct Boot(std::process::Child);
impl Drop for Boot {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn boot(w: &World) -> Boot {
    common::wait_until("boot policy", || w.root.join("boot.json").is_file());
    Boot(
        Command::new(worker_binary())
            .args(["1", "watchdog"])
            .arg(w.root.join("boot.json"))
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn journal(w: &World) -> Value {
    fs::read(w.root.join("guard/watchdog-state.json"))
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).unwrap())
        .unwrap_or_default()
}

fn wait_guard(w: &World, daemon: &mut Boot, what: &str, ready: impl Fn() -> bool) {
    common::wait_until(what, || {
        if ready() {
            return true;
        }
        assert!(daemon.0.try_wait().unwrap().is_none(), "watchdog exited before {what}");
        false
    });
    assert!(w.root.join("guard/watchdog-state.json").is_file());
}

fn stop_rows(w: &World) -> Vec<Value> {
    fs::read_to_string(w.root.join("stops")).unwrap().lines().map(|s| serde_json::from_str(s).unwrap()).collect()
}

#[test]
fn watchdog_renews_while_running_and_stops_after_client_death_even_across_restart() {
    let w = guarded(false);
    let line = format!(
        "echo yes > live; for i in {{1..160}}; do test ! -f '{}/stops' || break; sleep .1; done",
        w.root.display()
    );
    let mut child = command(&w, &["--", &line]).stdout(Stdio::null()).spawn().unwrap();
    let mut daemon = boot(&w);
    wait_guard(&w, &mut daemon, "first heartbeat", || journal(&w)["last"].is_u64());
    let first = journal(&w)["last"].as_u64().unwrap();
    wait_guard(&w, &mut daemon, "renewal during command", || {
        journal(&w)["last"].as_u64().is_some_and(|t| t > first) && w.root.join("rental/app/s1/src/live").is_file()
    });
    assert!(!w.root.join("stops").exists());
    child.kill().unwrap();
    child.wait().unwrap();
    let until = journal(&w)["lease_until"].clone();
    drop(daemon);
    let mut restarted = boot(&w);
    common::wait_until("watchdog stop after restart", || restarted.0.try_wait().unwrap().is_some());
    assert!(restarted.0.wait().unwrap().success());
    assert_eq!(until, journal(&w)["lease_until"]);
    assert_eq!(journal(&w)["stopping"], "lease");
    let stops = stop_rows(&w);
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0]["lease"], id(&w));
    assert_eq!(stops[0]["id"], journal(&w)["binding"]["id"]);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert!(ledger(&w).is_empty());
    check(&w, 0, &["reconcile", &id(&w)]);
    check(&w, 0, &["sweep", "rental"]);
    assert_eq!(free(&w), 1);
    assert_eq!(ledger(&w).len(), 1);
    assert!(!calls(&w).contains(&"release".into()));
}

#[test]
fn watchdog_cli_budget_deadline_is_irrevocable_and_invalid_stop_receipts_are_retried() {
    let w = guarded(true);
    fs::write(w.root.join("bad-receipt"), "").unwrap();
    let line =
        format!("for i in {{1..120}}; do test ! -f '{}/stops' || break; sleep .1; done; exit 17", w.root.display());
    let child = command(&w, &["--", &line]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let mut daemon = boot(&w);
    wait_guard(&w, &mut daemon, "first heartbeat", || journal(&w)["last"].is_u64());
    fs::write(w.root.join("guard/budget-until"), "0").unwrap();
    common::wait_until("budget stop", || w.root.join("stops").is_file());
    fs::write(w.root.join("guard/budget-until"), u64::MAX.to_string()).unwrap();
    common::wait_until("second receipt", || daemon.0.try_wait().unwrap().is_some());
    assert!(daemon.0.wait().unwrap().success());
    let stops = stop_rows(&w);
    assert_eq!(stops.len(), 2);
    assert_eq!(stops[0], stops[1]);
    assert_eq!(stops[0]["reason"], "budget");
    assert_eq!(journal(&w)["confirmed"], true);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(17), "{}", text(&out.stderr));
    assert!(boot(&w).0.wait().unwrap().success());
    assert_eq!(stop_rows(&w).len(), 2);
}

#[test]
fn watchdog_accounts_for_prior_uptime_before_accepting_a_heartbeat() {
    let w = guarded(false);
    fault(&w, "no-watchdog");
    run(&w, 125, &["--", "true"]);
    let path = w.root.join("boot.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let started = config["binding"]["watchdog"]["started"].as_u64().unwrap();
    config["booted_at"] = (started - 721).into();
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut daemon = boot(&w);
    common::wait_until("prior uptime stop", || daemon.0.try_wait().unwrap().is_some());
    assert!(daemon.0.wait().unwrap().success());
    assert_eq!(stop_rows(&w)[0]["reason"], "uptime");
    assert!(!w.root.join("guard/beat").exists());
}

#[test]
fn watchdog_lock_excludes_a_second_service_and_failed_state_write_still_requests_stop() {
    let w = guarded(false);
    fault(&w, "no-watchdog");
    run(&w, 125, &["--", "true"]);
    let mut daemon = boot(&w);
    wait_guard(&w, &mut daemon, "private watchdog socket", || w.root.join("guard/beat").exists());
    let second = Command::new(worker_binary()).args(["1", "watchdog"]).arg(w.root.join("boot.json")).output().unwrap();
    assert_eq!(second.status.code(), Some(125));
    assert!(text(&second.stderr).contains("already running"));
    assert!(!w.root.join("stops").exists());
    // Deny the next atomic rename without actually filling the volume.
    let state = w.root.join("guard/watchdog-state.json");
    fs::rename(&state, w.root.join("guard/previous")).unwrap();
    fs::create_dir(&state).unwrap();
    fs::write(w.root.join("guard/budget-until"), "0").unwrap();
    common::wait_until("state failure stop", || daemon.0.try_wait().unwrap().is_some());
    assert_eq!(daemon.0.wait().unwrap().code(), Some(125));
    assert_eq!(stop_rows(&w)[0]["reason"], "state");
}

#[test]
fn watchdog_cannot_be_granted_by_adding_a_tag() {
    let w = world(false, false);
    let cfg = fs::read_to_string(&w.config).unwrap().replace("auto=false", "auto=false\ntags=['cap:watchdog']");
    fs::write(&w.config, cfg).unwrap();
    let out = run(&w, 125, &["--need", "cap:watchdog", "--", "true"]);
    assert!(text(&out.stderr).contains("cap:watchdog"));
    assert!(calls(&w).is_empty());
}

#[test]
fn watchdog_missing_at_boot_refuses_delivery_and_cleans_up() {
    let w = guarded(false);
    fault(&w, "no-watchdog");
    let out = run(&w, 125, &["--need", "cap:watchdog", "--", "echo never"]);
    assert!(calls(&w).iter().any(|op| op == "acquire"));
    assert!(text(&out.stderr).contains("watchdog"), "{}", text(&out.stderr));
    assert!(!w.root.join("rental").exists());
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(free(&w), 1);
}

#[test]
fn watchdog_invalid_configuration_refuses_before_creation() {
    let w = guarded(true);
    let cfg = fs::read_to_string(&w.config).unwrap();
    for invalid in [
        cfg.replace("6s", "0s"),
        cfg.replace("12m", "5m"),
        cfg.replace(r#","{watchdog}""#, ""),
        cfg.replace("socket='/", "socket='"),
    ] {
        fs::write(&w.config, invalid).unwrap();
        run(&w, 125, &["--", "true"]);
    }
    assert!(calls(&w).is_empty());
}

#[test]
fn job_returns_summary_and_only_requested_artifacts() {
    for (cli, release) in [(false, "release"), (true, "delete")] {
        let w = world(cli, false);
        common::conformance::result_bundle(&w, "rental", "ssh", |args| command(&w, args));
        assert_eq!(resources(&w), serde_json::json!({}));
        assert_eq!(calls(&w).iter().filter(|o| *o == release).count(), 2);
        assert_eq!(ledger(&w).len(), 2);
    }
}

#[test]
fn protocol_connector_contract() {
    let w = world(false, true);
    common::conformance::check(&w, "rental", "host", "rented", |args| command(&w, args));
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(calls(&w).iter().filter(|o| *o == "release").count(), 2);
    let rows = ledger(&w);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r["provider"] == "studio" && r["billed_minutes"] == 2.0));
}
#[test]
fn cli_connector_contract() {
    let w = world(true, true);
    common::conformance::check(&w, "rental", "host", "rented", |args| command(&w, args));
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(calls(&w).iter().filter(|o| *o == "delete").count(), 2);
}

#[test]
fn lost_creation_holds_the_slot_until_explicit_cleanup_without_replay() {
    let w = world(false, false);
    fault(&w, "lost-create");
    run(&w, 125, &["--", "echo never"]);
    let run = id(&w);
    assert_eq!(free(&w), 0);
    assert!(ledger(&w).is_empty());
    check(&w, 1, &["reconcile", &run]);
    check(&w, 1, &["sweep", "rental"]);
    assert!(!calls(&w).iter().any(|op| op == "release"));
    check(&w, 0, &["cancel", &run]);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(free(&w), 1);
    assert_eq!(ledger(&w).len(), 1);
    assert_eq!(calls(&w).iter().filter(|o| *o == "acquire").count(), 1);
}

#[test]
fn lost_release_preserves_exit_and_recovers_the_charge_once() {
    let w = world(false, false);
    fault(&w, "lost-release");
    let out = run(&w, 23, &["--", "echo ok; exit 23"]);
    assert_eq!(text(&out.stdout), "ok\n");
    assert_eq!(free(&w), 0);
    let name = id(&w);
    assert!(ledger(&w).is_empty());
    check(&w, 0, &["reconcile", &name]);
    check(&w, 0, &["reconcile", &name]);
    assert_eq!(free(&w), 1);
    let rows = ledger(&w);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["seconds"], 62);
    let record = check(&w, 0, &["record", &name]);
    let v: Value = serde_json::from_slice(&record.stdout).unwrap();
    assert_eq!(v["record"]["exit"], 23);
    assert_eq!(v["record"]["execution"]["transport"], "ssh");
    assert_eq!(v["record"]["charge"]["provider"], "studio");
    assert_eq!(calls(&w).iter().filter(|o| *o == "release").count(), 1);
}

#[test]
fn no_create_for_missing_capabilities_or_bad_handshake() {
    let w = world(false, false);
    for need in ["trust:own", "cap:multi_exec", "cap:keep", "tool:git", "sdk>=50"] {
        run(&w, 125, &["--need", need, "--", "touch never"]);
    }
    assert!(calls(&w).is_empty());
    for mode in ["wrong-version", "wrong-account", "broken-list"] {
        fault(&w, mode);
        let o = run(&w, 125, &["--", "echo never"]);
        assert!(!text(&o.stderr).contains("PRIVATE-CREDENTIAL"));
        assert_eq!(free(&w), 1);
    }
    assert_eq!(calls(&w), ["list", "list", "list"]);
}
#[test]
fn address_is_data_and_bad_address_releases_without_ssh() {
    let w = world(false, false);
    fault(&w, "bad-address");
    let out = run(&w, 125, &["--", "touch never"]);
    assert!(text(&out.stderr).contains("invalid provider SSH address"), "{}", text(&out.stderr));
    assert!(!w.root.join("rental").exists());
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(free(&w), 1);
}

#[test]
fn wrong_machine_and_changed_account_never_authorize_deletion() {
    let w = world(false, false);
    fault(&w, "mismatch");
    run(&w, 125, &["--", "echo never"]);
    let run = id(&w);
    check(&w, 125, &["cancel", &run]);
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, cfg.replace("account=\"test\"", "account=\"other\"")).unwrap();
    let before = calls(&w);
    let result = check(&w, 125, &["cancel", &run]);
    assert!(text(&result.stderr).contains("destination changed"), "{}", text(&result.stderr));
    assert_eq!(before, calls(&w));
    assert!(!before.iter().any(|o| o == "release"));
    fs::write(&w.config, cfg).unwrap();
    fault(&w, "");
    check(&w, 0, &["cancel", &run]);
    assert_eq!(free(&w), 1);
}

#[test]
fn cli_delete_must_be_confirmed_and_unknown_resources_stay_put() {
    let w = world(true, false);
    fault(&w, "delayed");
    run(&w, 0, &["--", "true"]);
    assert_eq!(free(&w), 0);
    check(&w, 1, &["reconcile"]);
    let run = id(&w);
    fault(&w, "");
    check(&w, 0, &["cancel", &run]);
    let foreign = serde_json::json!({"other":{"name":"xt-0123456789abcdef0123456789abcdef","id":"other","address":"foreign.invalid"}});
    fs::write(w.root.join("resources.json"), foreign.to_string()).unwrap();
    check(&w, 1, &["sweep", "rental"]);
    assert_eq!(resources(&w), foreign);
}

#[test]
fn provider_timeout_does_not_retry_creation() {
    let w = world(false, false);
    fault(&w, "stall");
    let out = command(&w, &["--timeout", "3s", "--", "true"]).stdout(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", text(&out.stderr));
    assert_eq!(free(&w), 0);
    check(&w, 0, &["cancel", &id(&w)]);
    assert_eq!(calls(&w).iter().filter(|o| *o == "acquire").count(), 1);
}

#[test]
fn owner_death_does_not_drop_the_claim_or_cancel_on_observation() {
    let w = world(false, false);
    fault(&w, "waiting");
    let mut child = command(&w, &["--", "echo never"]).stderr(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
    common::wait_until("machine created without receipt", || w.root.join("resources.json").exists());
    child.kill().unwrap();
    child.wait().unwrap();
    let run = id(&w);
    assert_eq!(free(&w), 0);
    check(&w, 1, &["reconcile", &run]);
    assert_eq!(resources(&w).as_object().unwrap().len(), 1);
    let pending = check(&w, 0, &["usage", "--json"]);
    let usage: Value = serde_json::from_slice(&pending.stdout).unwrap();
    assert_eq!(usage["pending"][0]["minutes"], 10.0);
    assert_eq!(usage["pending"][0]["provider"], "studio");
    check(&w, 0, &["cancel", &run]);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(free(&w), 1);
    assert_eq!(ledger(&w).len(), 1);
}

#[test]
fn cancellation_of_a_live_command_releases_after_ssh_cleanup() {
    let w = world(false, false);
    let p = command(&w, &["--", "echo started > live; sleep 40"])
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    common::wait_until("running worker", || w.root.join("rental/app/s1/src/live").is_file());
    let run = id(&w);
    check(&w, 0, &["sweep", "rental"]);
    assert!(!calls(&w).iter().any(|o| o == "release"));
    check(&w, 0, &["cancel", &run]);
    let stopped = p.wait_with_output().unwrap();
    assert_eq!(stopped.status.code(), Some(130), "{}", text(&stopped.stderr));
    assert_eq!(calls(&w).iter().filter(|o| *o == "release").count(), 1);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(free(&w), 1);
}

#[test]
fn spending_and_eligibility_are_checked_before_creation() {
    let w = world(false, false);
    let cfg =
        fs::read_to_string(&w.config).unwrap().replace("included_minutes=20", "included_minutes=1\nminimum_minutes=3");
    fs::write(&w.config, cfg).unwrap();
    check(&w, 2, &["left", "rental", "--timeout", "20s"]);
    run(&w, 125, &["--timeout", "20s", "--paid", "never", "--", "true"]);
    run(&w, 125, &["--timeout", "10m", "--", "true"]);
    for policy in ["always", "ask", "after 1s"] {
        let refused = run(&w, 125, &["--timeout", "20s", "--paid", policy, "--", "true"]);
        assert!(text(&refused.stderr).contains("included minutes"), "{}", text(&refused.stderr));
    }
    run(&w, 125, &["--timeout", "20s", "--", "true"]);
    assert!(calls(&w).is_empty());
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, cfg.replace("included_minutes=1", "included_minutes=3")).unwrap();
    fault(&w, "lost-release");
    run(&w, 0, &["--timeout", "20s", "--", "true"]);
    let pending = check(&w, 0, &["usage", "--json"]);
    let usage: Value = serde_json::from_slice(&pending.stdout).unwrap();
    assert_eq!(usage["pending"][0]["minutes"], 3.0);
    assert_eq!(usage["pending"][0]["usd_micros"], 0);
    check(&w, 0, &["reconcile"]);
    let rows = ledger(&w);
    assert_eq!(rows[0]["billed_minutes"], 3.0);
    assert_eq!(rows[0]["usd_micros"], 0);
}

#[test]
fn renamed_machine_cannot_count_as_deleted() {
    let w = world(true, false);
    fault(&w, "rename");
    run(&w, 0, &["--", "true"]);
    assert_eq!(free(&w), 0);
    let out = check(&w, 1, &["reconcile"]);
    assert!(text(&out.stderr).contains("renamed"), "{}", text(&out.stderr));
    assert_eq!(calls(&w).iter().filter(|o| *o == "delete").count(), 1);
    assert!(ledger(&w).is_empty());
}

#[test]
fn refuses_unsafe_cli_templates_before_any_process_starts() {
    let w = world(true, false);
    let cfg = fs::read_to_string(&w.config).unwrap();
    for (needle, change) in [
        ("{expires_at}", "3600"),
        ("{lease}", "unset"),
        ("included_minutes=20", "price_per_minute='0.50usd'"),
        ("{id}", "anything"),
        ("{account}", "other"),
        ("{offer.size}", "{offer.unknown}"),
        ("/usr/bin/python3", "python3"),
        ("max_job_minutes=10", "cost='own'\nmax_job_minutes=10"),
        ("max_job_minutes=10", ""),
    ] {
        fs::write(&w.config, cfg.replace(needle, change)).unwrap();
        run(&w, 125, &["--", "true"]);
    }
    assert!(calls(&w).is_empty());
}

#[test]
fn provider_environment_cannot_be_sent_to_the_worker() {
    let w = world(false, false);
    let cfg =
        fs::read_to_string(&w.config).unwrap().replace("dirty_tree=true", "dirty_tree=true\nenv=['CLOUD_ACCESS']");
    fs::write(&w.config, cfg).unwrap();
    let out =
        command(&w, &["--env", "CLOUD_ACCESS", "--", "true"]).env("CLOUD_ACCESS", "synthetic-key").output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains("synthetic-key"));
    assert!(calls(&w).is_empty());
}

#[test]
fn sweep_releases_a_confirmed_idle_machine_but_never_a_wrong_lease_tag() {
    for cli in [false, true] {
        let w = world(cli, false);
        fault(&w, "delayed");
        run(&w, 0, &["--", "true"]);
        assert_eq!(free(&w), 0);
        let db = w.root.join("resources.json");
        let original = resources(&w);
        let mut wrong = original.clone();
        wrong.as_object_mut().unwrap().values_mut().next().unwrap()["lease"] = "foreign".into();
        fs::write(&db, wrong.to_string()).unwrap();
        fault(&w, "");
        check(&w, 1, &["sweep", "rental"]);
        check(&w, 125, &["cancel", &id(&w)]);
        assert_eq!(resources(&w), wrong);
        fs::write(&db, original.to_string()).unwrap();
        check(&w, 0, &["sweep", "rental"]);
        assert_eq!(resources(&w), serde_json::json!({}));
        assert_eq!(free(&w), 1);
        assert_eq!(ledger(&w).len(), 1);
    }
}

#[test]
fn cli_lost_create_recovers_the_exact_tagged_id_only_on_explicit_cancel() {
    let w = world(true, false);
    fault(&w, "lost-create");
    run(&w, 125, &["--", "true"]);
    let run = id(&w);
    check(&w, 1, &["sweep", "rental"]);
    assert!(!calls(&w).contains(&"delete".to_owned()));
    check(&w, 0, &["cancel", &run]);
    assert_eq!(free(&w), 1);
    assert_eq!(resources(&w), serde_json::json!({}));
    let record = check(&w, 0, &["record", &run]);
    let v: Value = serde_json::from_slice(&record.stdout).unwrap();
    assert!(v["record"]["provider"]["machine"]["id"].is_string());
    assert_eq!(v["record"]["provider"]["machine"]["lease"], run);
}

#[test]
fn two_offers_share_one_reservation_even_after_the_caller_exits() {
    let w = world(false, false);
    let cfg =
        fs::read_to_string(&w.config).unwrap().replace("included_minutes=20", "included_minutes=3\nminimum_minutes=3");
    let (_, target) = cfg.split_once("[targets.rental]").unwrap();
    fs::write(&w.config, format!("{cfg}\n[targets.second]\n{target}")).unwrap();
    let left = ["left", "second", "--timeout", "20s"];
    check(&w, 0, &left);
    fault(&w, "lost-release");
    run(&w, 0, &["--timeout", "20s", "--", "true"]);
    assert_eq!(free(&w), 0);
    check(&w, 1, &left);
    check(&w, 0, &["reconcile"]);
    check(&w, 2, &left);
    check(&w, 125, &["run", "-t", "second", "--timeout", "20s", "--paid", "always", "--", "true"]);
    assert_eq!(calls(&w).iter().filter(|op| *op == "acquire").count(), 1);
}

fn public_host_key(seed: u8) -> String {
    use russh::keys::{PrivateKey, ssh_key::private::Ed25519Keypair};
    let k: PrivateKey = Ed25519Keypair::from_seed(&[seed; 32]).into();
    k.public_key().to_openssh().unwrap()
}

fn provider_endpoint(w: &World, cli: bool, port: Value, keys: Value, next: bool) {
    let value = if cli {
        serde_json::json!({"connection":{"sshPort":port,"hostKeys":keys}})
    } else {
        serde_json::json!({"port":port,"host_keys":keys})
    };
    fs::write(w.root.join(if next { "next-endpoint.json" } else { "endpoint.json" }), value.to_string()).unwrap();
}

fn pinned_world(cli: bool) -> World {
    let w = world(cli, false);
    let mut cfg = fs::read_to_string(&w.config).unwrap().replace("dirty_tree=true", "dirty_tree=true\npinned_ssh=true");
    if cli {
        cfg = cfg.replace(
            "address=\"/address\"",
            "address=\"/address\"\nport='/connection/sshPort'\nhost_keys='/connection/hostKeys'",
        );
    }
    fs::write(&w.config, cfg).unwrap();
    provider_endpoint(&w, cli, 2207.into(), serde_json::json!([public_host_key(1), public_host_key(2)]), false);
    w
}

#[test]
fn both_adapters_pin_the_dynamic_port_and_key_set_until_the_last_ssh_call() {
    use std::os::unix::fs::PermissionsExt;
    for cli in [false, true] {
        let w = pinned_world(cli);
        provider_endpoint(&w, cli, 2207.into(), serde_json::json!([public_host_key(2), public_host_key(1)]), true);
        ssh_probe(&w, ":", "");
        let wrapper = w.root.join("test-ssh");
        let script = fs::read_to_string(&wrapper).unwrap().replacen(
            "#!/bin/sh",
            &format!(
                r#"#!/bin/sh
set -eu
file=
alias_name=
for arg in "$@"; do
  case "$arg" in
    UserKnownHostsFile=*) file=${{arg#*=}} ;;
    HostKeyAlias=*) alias_name=${{arg#*=}} ;;
  esac
done
case "$*" in *"-F /dev/null"*"GlobalKnownHostsFile=/dev/null"*"-p 2207 builder@builder.invalid"*) ;; *) exit 81 ;; esac
test -f "$file" && test -n "$alias_name" || exit 82
test "$(wc -l < "$file")" -eq 2
grep -Fx "$alias_name {}" "$file" >/dev/null
grep -Fx "$alias_name {}" "$file" >/dev/null
echo "$file" >> '{}/seen-pins'
"#,
                public_host_key(1),
                public_host_key(2),
                w.root.display()
            ),
            1,
        );
        fs::write(&wrapper, script).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        let output =
            run(&w, 17, &["--need", "cap:pinned_ssh", "--fetch", "out", "--", "cat a.txt && cp a.txt out && exit 17"]);
        assert_eq!(text(&output.stdout), "a1\n");
        let used = fs::read_to_string(w.root.join("seen-pins")).unwrap();
        assert!(used.lines().count() >= 3);
        assert!(used.lines().all(|p| p == used.lines().next().unwrap() && !Path::new(p).exists()));
        assert_eq!(resources(&w), serde_json::json!({}));
        assert_eq!(ledger(&w).len(), 1);
        let record = check(&w, 0, &["record", &id(&w)]);
        assert!(!text(&record.stdout).contains(&public_host_key(1)));
        let data: Value = serde_json::from_slice(&record.stdout).unwrap();
        let evidence = &data["record"]["provider"]["ssh"];
        assert_eq!(evidence["port"], 2207);
        let keys = evidence["allowed_fingerprints"].as_array().unwrap();
        assert_eq!(keys.len(), 2);
        assert!(keys.iter().all(|key| key.as_str().unwrap().starts_with("SHA256:")));
    }
}

#[test]
fn endpoint_change_after_probe_stops_before_delivery_and_preserves_machine_cleanup() {
    for cli in [false, true] {
        for port in [2207, 2222] {
            let w = pinned_world(cli);
            let keys = if port == 2207 {
                serde_json::json!([public_host_key(3)])
            } else {
                serde_json::json!([public_host_key(1), public_host_key(2)])
            };
            provider_endpoint(&w, cli, port.into(), keys, true);
            ssh_probe(&w, ":", "");
            let out = run(&w, 125, &["--", "echo unexpected"]);
            assert!(text(&out.stderr).contains("port or keys changed"), "{}", text(&out.stderr));
            assert_eq!(fs::read_to_string(w.root.join("probed")).unwrap(), "probe\n");
            assert!(!w.root.join("rental").exists());
            assert_eq!(resources(&w), serde_json::json!({}));
            assert_eq!(free(&w), 1);
        }
    }
}

#[test]
fn missing_or_malformed_pins_never_fall_back_to_local_trust() {
    use serde_json::json;
    for (port, keys) in [
        (json!(0), json!([public_host_key(1)])),
        (json!(65536), json!([public_host_key(1)])),
        (json!("22"), json!([public_host_key(1)])),
        (json!(22), json!([])),
        (json!(22), Value::Null),
        (json!(22), json!(["ssh-ed25519 nonsense"])),
        (json!(22), json!([format!("{}\n* {}", public_host_key(1), public_host_key(2))])),
        (json!(22), json!([public_host_key(1), public_host_key(1)])),
    ] {
        let w = pinned_world(false);
        provider_endpoint(&w, false, port, keys, false);
        ssh_probe(&w, ":", "");
        run(&w, 125, &["--", "echo unexpected"]);
        assert!(!w.root.join("probed").exists());
        assert_eq!(resources(&w), json!({}));
        assert_eq!(free(&w), 1);
    }
}

#[test]
fn pinned_transport_requires_explicit_mapping_and_cannot_be_claimed_by_a_tag() {
    let w = world(false, false);
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, format!("{cfg}\ntags=['pinned_ssh']\n")).unwrap();
    run(&w, 125, &["--need", "cap:pinned_ssh", "--", "true"]);
    assert!(calls(&w).is_empty());
    let w = pinned_world(true);
    let cfg = fs::read_to_string(&w.config).unwrap();
    for bad in [
        cfg.replace("pinned_ssh=true", ""),
        cfg.replace("port='/connection/sshPort'", ""),
        cfg.replace("host_keys='/connection/hostKeys'", ""),
        format!("{cfg}\nssh_options=['-F','other']\n"),
    ] {
        fs::write(&w.config, bad).unwrap();
        check(&w, 125, &["targets", "--json"]);
    }
    assert!(calls(&w).is_empty());
    fs::write(&w.config, format!("{cfg}\nport=2022\n")).unwrap();
    ssh_probe(&w, ":", "");
    run(&w, 125, &["--", "true"]);
    assert!(!w.root.join("probed").exists());
    assert_eq!(resources(&w), serde_json::json!({}));
}

fn pool_world(cli: bool, minutes: u32, settings: &str) -> World {
    let w = world(cli, false);
    let config = fs::read_to_string(&w.config)
        .unwrap()
        .replace("included_minutes=20", &format!("included_minutes={minutes}\n{settings}"));
    fs::write(&w.config, config).unwrap();
    w
}

fn warm_up(w: &World) -> Boot {
    let mut owner = Boot(client(w, &["warm", "rental", "--once"]).spawn().unwrap());
    common::wait_until("ready rental", || {
        assert!(owner.0.try_wait().unwrap().is_none(), "owner exited before readiness");
        fs::read_dir(w.state.join("runs"))
            .is_ok_and(|mut files| files.any(|f| f.unwrap().path().join("ready.json").exists()))
    });
    owner
}

fn drain(owner: &mut Boot, success: bool) {
    common::wait_until("pool drain", || owner.0.try_wait().unwrap().is_some());
    assert_eq!(owner.0.wait().unwrap().success(), success);
}

#[test]
fn warm_lifetime_is_reserved_once_across_sequential_commands() {
    for cli in [false, true] {
        let w = pool_world(cli, 10, "warm=1");
        let mut owner = warm_up(&w);
        let parent = id(&w);
        let pending: Value = serde_json::from_slice(&check(&w, 0, &["usage", "--json"]).stdout).unwrap();
        assert_eq!(pending["providers"]["studio"]["held_minutes"], 10.0);
        assert_eq!(pending["pending"].as_array().unwrap().len(), 1);
        assert_eq!(free(&w), 0);
        assert!(text(&check(&w, 0, &["left", "rental"]).stdout).contains("warm rental ready"));
        assert_eq!(pending["providers"]["studio"]["warm_pool_held_minutes"], 10.0);
        fault(&w, "sold-out");
        for code in [0, 17] {
            let out = run(
                &w,
                code,
                &["--timeout", "12s", "--need", "cap:warm_pool", "--", &format!("cat a.txt; exit {code}")],
            );
            assert!(!out.stdout.is_empty(), "{}", text(&out.stderr));
        }
        check(&w, 0, &["hold", "rental"]);
        assert!(text(&check(&w, 1, &["left", "rental"]).stdout).contains("held"));
        drain(&mut owner, true);
        let report: Value = serde_json::from_slice(&check(&w, 0, &["usage", "--json"]).stdout).unwrap();
        let totals = &report["providers"]["studio"];
        assert_eq!(totals["runs"], 2);
        assert_eq!(totals["warm_pool_minutes"], totals["billed_minutes"]);
        assert_eq!(totals["warm_pool_held_minutes"], 0.0);
        let rows = ledger(&w);
        assert_eq!(rows.len(), 3, "{rows:?}");
        for row in rows.iter().filter(|r| r["warm_parent"] == parent) {
            let recorded: Value =
                serde_json::from_slice(&check(&w, 0, &["record", row["run"].as_str().unwrap()]).stdout).unwrap();
            assert_eq!(recorded["record"]["warm_parent"], parent);
            let candidate = &recorded["record"]["placement"]["candidates"]["rental"];
            assert_eq!(candidate["maximum_units"], 0.0);
            assert_eq!(candidate["maximum_usd_micros"], 0);
        }
        assert!(text(&check(&w, 0, &["usage"]).stdout).contains("studio warm pool"));
        assert_eq!(rows.iter().filter(|r| r["warm_pool"] == true).count(), 1);
        assert_eq!(rows.iter().filter(|r| r["warm_parent"] == parent && r["billed_minutes"] == 0.0).count(), 2);
        assert_eq!(calls(&w).iter().filter(|o| *o == if cli { "create" } else { "acquire" }).count(), 1);
        assert_eq!(calls(&w).iter().filter(|o| *o == if cli { "delete" } else { "release" }).count(), 1);
        assert_eq!(resources(&w), serde_json::json!({}));
    }
}

#[test]
fn warm_refuses_invalid_windows_excess_slots_and_insufficient_minutes() {
    for (minutes, settings) in
        [(9, "warm=1"), (10, "warm=2"), (10, "warm_hours='08:00-17:00'"), (10, "warm=1\nwarm_hours='11:00-11:01'")]
    {
        let w = pool_world(false, minutes, settings);
        check(&w, 125, &["warm", "rental", "--once"]);
        assert!(calls(&w).is_empty());
    }
}

#[test]
fn warm_owner_death_does_not_release_a_busy_machine() {
    let w = pool_world(false, 10, "warm=1");
    let mut owner = warm_up(&w);
    let parent = id(&w);
    let mut job = Boot(command(&w, &["--", "touch live; while ! test -e finish; do sleep 0.1; done"]).spawn().unwrap());
    let src = w.root.join("rental/app/s1/src");
    common::wait_until("active borrower", || src.join("live").exists());
    owner.0.kill().unwrap();
    owner.0.wait().unwrap();
    let err = check(&w, 125, &["cancel", &parent]);
    assert!(text(&err.stderr).contains("still in use"), "{}", text(&err.stderr));
    assert!(!calls(&w).iter().any(|s| s == "release"));
    fs::write(src.join("finish"), "").unwrap();
    drain(&mut job, true);
    check(&w, 0, &["sweep", "rental"]);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(ledger(&w).len(), 2);
}

#[test]
fn warm_shutdown_drains_the_command_and_holds_an_unknown_charge() {
    let w = pool_world(false, 10, "warm=1");
    let mut owner = warm_up(&w);
    let parent = id(&w);
    let mut job = Boot(command(&w, &["--", "touch live; while ! test -e finish; do sleep 0.1; done"]).spawn().unwrap());
    let src = w.root.join("rental/app/s1/src");
    common::wait_until("active borrower", || src.join("live").exists());
    fault(&w, "lost-release");
    assert!(Command::new("kill").args(["-TERM", &owner.0.id().to_string()]).status().unwrap().success());
    common::wait_until("pool withdrawing", || w.state.join("runs").join(&parent).join("retire").exists());
    assert!(!calls(&w).iter().any(|s| s == "release"));
    fs::write(src.join("finish"), "").unwrap();
    drain(&mut job, true);
    drain(&mut owner, false);
    assert_eq!(free(&w), 0);
    let usage: Value = serde_json::from_slice(&check(&w, 0, &["usage", "--json"]).stdout).unwrap();
    assert_eq!(usage["providers"]["studio"]["warm_pool_held_minutes"], 10.0);
    check(&w, 0, &["reconcile", &parent]);
    assert_eq!(free(&w), 1);
    assert_eq!(ledger(&w).len(), 2);
    assert_eq!(calls(&w).iter().filter(|s| *s == "release").count(), 1);
}

#[test]
fn warm_workspace_change_retires_before_reassignment() {
    let w = pool_world(false, 20, "warm=1");
    let mut owner = warm_up(&w);
    run(&w, 0, &["--timeout", "12s", "--", "true"]);
    run(&w, 0, &["--timeout", "12s", "--workspace", "next", "--", "true"]);
    drain(&mut owner, true);
    let events: Vec<_> = calls(&w).into_iter().filter(|s| s == "acquire" || s == "release").collect();
    assert_eq!(events, ["acquire", "release", "acquire", "release"]);
}

#[test]
fn warm_changed_endpoint_refuses_delivery_and_retires() {
    let w = pool_world(false, 10, "warm=1");
    let mut owner = warm_up(&w);
    let file = w.root.join("resources.json");
    let rows = fs::read_to_string(&file).unwrap().replace("builder.invalid", "replacement.invalid");
    fs::write(file, rows).unwrap();
    let out = run(&w, 125, &["--timeout", "10s", "--", "touch unexpected"]);
    assert!(text(&out.stderr).contains("warm SSH endpoint changed"), "{}", text(&out.stderr));
    assert!(!w.root.join("rental/app/s1/src/unexpected").exists());
    drain(&mut owner, true);
    assert_eq!(resources(&w), serde_json::json!({}));
}

#[test]
fn warm_concurrent_commands_share_one_slot_in_order() {
    let w = pool_world(false, 10, "warm=1");
    let mut owner = warm_up(&w);
    let parent = id(&w);
    let mut first = Boot(
        command(&w, &["--no-source", "--", "touch active; while ! test -e finish; do sleep 0.1; done; touch finished"])
            .spawn()
            .unwrap(),
    );
    let src = w.root.join("rental/machine/s1/machine");
    common::wait_until("active borrower", || src.join("active").exists());
    let mut second = Boot(command(&w, &["--no-source", "--", "test -f finished && touch next"]).spawn().unwrap());
    common::wait_until("second queued", || fs::read_dir(w.state.join("runs")).unwrap().count() == 3);
    assert_eq!(calls(&w).iter().filter(|s| *s == "acquire").count(), 1);
    assert!(!src.join("next").exists());
    fs::write(src.join("finish"), "").unwrap();
    drain(&mut first, true);
    drain(&mut second, true);
    assert!(src.join("next").exists());
    check(&w, 0, &["cancel", &parent]);
    drain(&mut owner, true);
    assert_eq!(calls(&w).iter().filter(|s| *s == "acquire").count(), 1);
    assert_eq!(ledger(&w).len(), 3);
}

#[test]
fn warm_disappeared_borrower_forces_retirement() {
    let w = pool_world(false, 10, "warm=1");
    let mut owner = warm_up(&w);
    let mut job = Boot(command(&w, &["--no-source", "--", "touch live; sleep 1"]).spawn().unwrap());
    let src = w.root.join("rental/machine/s1/machine");
    common::wait_until("borrower started", || src.join("live").exists());
    job.0.kill().unwrap();
    job.0.wait().unwrap();
    drain(&mut owner, false);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(free(&w), 1);
    assert_eq!(ledger(&w).len(), 1);
    let rows = fs::read_dir(w.state.join("runs"))
        .unwrap()
        .map(|f| serde_json::from_slice::<Value>(&fs::read(f.unwrap().path().join("meta.json")).unwrap()).unwrap())
        .collect::<Vec<_>>();
    assert!(rows.iter().any(|r| r["warm_parent"].is_string() && r["state"] == "cancelled"), "{rows:?}");
}

#[test]
fn warm_cancel_one_slot_keeps_the_other_available() {
    let w = pool_world(false, 20, "slots=2\nwarm=2");
    fs::write(w.root.join("atomic-inventory"), "").unwrap();
    let mut owner = warm_up(&w);
    let ready = || {
        fs::read_dir(w.state.join("runs"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().join("ready.json").exists())
            .map(|e| e.file_name().into_string().unwrap())
            .collect::<Vec<_>>()
    };
    common::wait_until("two separate warm slots", || ready().len() == 2);
    let ids = ready();
    let pending: Value = serde_json::from_slice(&check(&w, 0, &["usage", "--json"]).stdout).unwrap();
    assert_eq!(pending["providers"]["studio"]["warm_pool_held_minutes"], 20.0);
    check(&w, 125, &["warm", "rental", "--once"]);
    check(&w, 0, &["cancel", &ids[0]]);
    assert_eq!(ready(), [ids[1].clone()]);
    assert_eq!(resources(&w).as_object().unwrap().len(), 1);
    run(&w, 0, &["--timeout", "12s", "--", "true"]);
    assert!(ledger(&w).iter().any(|r| r["warm_parent"] == ids[1]));
    check(&w, 0, &["cancel", &ids[1]]);
    drain(&mut owner, true);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(ledger(&w).len(), 3);
}

#[test]
fn warm_watchdog_renews_during_drain() {
    let w = guarded(false);
    let config = fs::read_to_string(&w.config).unwrap().replace("max_job_minutes=10", "max_job_minutes=10\nwarm=1");
    fs::write(&w.config, config).unwrap();
    let mut owner = Boot(client(&w, &["warm", "rental", "--once"]).spawn().unwrap());
    let mut daemon = boot(&w);
    wait_guard(&w, &mut daemon, "ready machine", || w.state.join("runs").join(id(&w)).join("ready.json").exists());
    let mut job = Boot(
        command(
            &w,
            &[
                "--no-source",
                "--",
                "touch live; for i in {1..120}; do test ! -f finish || exit 0; sleep .1; done; exit 1",
            ],
        )
        .spawn()
        .unwrap(),
    );
    let src = w.root.join("rental/machine/s1/machine");
    common::wait_until("active borrower", || src.join("live").exists());
    assert!(Command::new("kill").args(["-TERM", &owner.0.id().to_string()]).status().unwrap().success());
    let start = journal(&w)["last"].as_u64().unwrap();
    wait_guard(&w, &mut daemon, "renewal after signal", || {
        journal(&w)["last"].as_u64().is_some_and(|t| t >= start + 4)
    });
    assert!(!w.root.join("stops").exists());
    fs::write(src.join("finish"), "").unwrap();
    drain(&mut job, true);
    drain(&mut owner, true);
    assert_eq!(resources(&w), serde_json::json!({}));
}

#[test]
fn warm_reservations_across_targets_share_the_provider_allowance() {
    let w = pool_world(false, 10, "warm=1");
    let config = fs::read_to_string(&w.config).unwrap();
    let other = config.split_once("[targets.rental]").unwrap().1;
    fs::write(&w.config, format!("{config}\n[targets.other]\n{other}")).unwrap();
    let mut owner = warm_up(&w);
    let refused = check(&w, 125, &["warm", "other", "--once"]);
    assert!(text(&refused.stderr).contains("insufficient included minutes"));
    assert_eq!(calls(&w).iter().filter(|s| *s == "acquire").count(), 1);
    check(&w, 0, &["hold", "rental"]);
    drain(&mut owner, true);
}

#[test]
fn warm_continuous_replaces_idle_rental_then_drains_on_config_change() {
    let w = pool_world(false, 20, "warm=1");
    let mut owner = Boot(client(&w, &["warm", "rental"]).spawn().unwrap());
    let ready = || {
        fs::read_dir(w.state.join("runs"))
            .ok()?
            .flatten()
            .find(|e| e.path().join("ready.json").exists())
            .map(|e| e.file_name().into_string().unwrap())
    };
    common::wait_until("first warm slot", || ready().is_some());
    let first = ready().unwrap();
    check(&w, 0, &["cancel", &first]);
    common::wait_until("replacement", || ready().is_some_and(|id| id != first));
    let config = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, format!("{config}\n# reviewed and changed\n")).unwrap();
    drain(&mut owner, false);
    assert_eq!(resources(&w), serde_json::json!({}));
    assert_eq!(ledger(&w).len(), 2);
    assert_eq!(calls(&w).iter().filter(|s| *s == "acquire").count(), 2);
}
