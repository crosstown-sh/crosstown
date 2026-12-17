//! The built-in boat.dev driver against a loopback fake of boat's API. The
//! sandbox's SSH goes to the fake ssh, which runs the job on this machine.
mod common;
use common::{
    World,
    fake_boat::{FakeBoat, KEY, host_key},
    text,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

fn tests() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

/// A boat target whose SSH wrapper insists on the lease's own key and the
/// pinned host key boat reported, and never sees the API key.
fn world(boat: &FakeBoat, offers: &str, provider: &str) -> World {
    let w = World::new("");
    let root = w.root.display();
    let wrapper = w.root.join("boat-ssh");
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
set -eu
[ -z "${{BOAT_TOKEN:-}}" ] || exit 78
case "$*" in *boat_*) exit 79 ;; esac
case "$*" in
  *StrictHostKeyChecking=yes*ControlPath=none*ForwardAgent=no*ClearAllForwardings=yes*) ;;
  *) exit 77 ;;
esac
case "$*" in *"-F /dev/null"*"GlobalKnownHostsFile=/dev/null"*"IdentitiesOnly=yes -i "*"-p 22 user@203.0.113.10"*) ;; *) exit 81 ;; esac
key= file= next=
for arg in "$@"; do
  [ "$next" = i ] && key=$arg
  next=
  [ "$arg" = -i ] && next=i
  case "$arg" in UserKnownHostsFile=*) file=${{arg#*=}} ;; esac
done
test -f "$key" && test "$(ls -ld "$key" | cut -c1-10)" = -rw------- || exit 82
test "$(ls -ld "$(dirname "$key")" | cut -c1-10)" = drwx------ || exit 82
grep -q 'OPENSSH PRIVATE KEY' "$key" || exit 83
grep -qF "$(cat '{root}/expect-host-key')" "$file" || exit 84
echo "$key" >> '{root}/seen-keys'
exec '{}/fake-ssh' "$@"
"#,
            tests().display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(w.root.join("expect-host-key"), host_key(1)).unwrap();
    let spec = format!(
        r#"
[providers.{provider}.machine]
driver="boat"
account="team"
env=["BOAT_TOKEN"]
pinned_ssh=true
dirty_tree=true
api_url="{}"

[targets.boat]
kind="external"
{}
work_dir="{root}/sandbox"
ssh=["{}"]
max_job_minutes=10
included_minutes=30
{offers}
auto=false
"#,
        boat.url,
        if provider == "studio" { String::new() } else { format!("provider='{provider}'") },
        wrapper.display(),
    );
    fs::write(&w.config, fs::read_to_string(&w.config).unwrap() + &spec).unwrap();
    w
}

fn client(w: &World, args: &[&str]) -> Command {
    let mut c = w.xt(args);
    c.env("BOAT_TOKEN", KEY);
    c
}

fn command(w: &World, args: &[&str]) -> Command {
    let mut c = client(w, &["run", "-t", "boat"]);
    c.args(args);
    c
}

fn run(w: &World, code: i32, args: &[&str]) -> Output {
    let out = command(w, args).output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{} {}", text(&out.stdout), text(&out.stderr));
    out
}

fn check(w: &World, code: i32, args: &[&str]) -> Output {
    let out = client(w, args).output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{} {}", text(&out.stdout), text(&out.stderr));
    out
}

fn id(w: &World) -> String {
    let mut runs: Vec<_> = fs::read_dir(w.state.join("runs"))
        .unwrap()
        .flatten()
        .map(|e| (e.metadata().unwrap().modified().unwrap(), e.file_name().to_string_lossy().into_owned()))
        .collect();
    runs.sort();
    runs.pop().unwrap().1
}

fn ledger(w: &World) -> Vec<Value> {
    let mut rows = vec![];
    for file in fs::read_dir(w.state.join("ledger")).into_iter().flatten().flatten() {
        for line in fs::read_to_string(file.path()).unwrap().lines() {
            rows.push(serde_json::from_str(line).unwrap());
        }
    }
    rows
}

fn record(w: &World, run: &str) -> Value {
    serde_json::from_slice(&check(w, 0, &["record", run]).stdout).unwrap()
}

fn free(w: &World) -> usize {
    let v: Value = serde_json::from_slice(&check(w, 0, &["targets", "--json"]).stdout).unwrap();
    v["targets"].as_array().unwrap().iter().find(|t| t["name"] == "boat").unwrap()["free_slots"]
        .as_array()
        .unwrap()
        .len()
}

/// Every file under the state directory, for secrets that must not be there.
fn state_text(w: &World) -> String {
    fn walk(dir: &Path, out: &mut String) {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if let Ok(b) = fs::read(&p) {
                out.push_str(&String::from_utf8_lossy(&b));
            }
        }
    }
    let mut out = String::new();
    walk(&w.state, &mut out);
    out
}

fn envelope(status: u16, code: &str) -> Value {
    json!({"ok":false,"type":"sandbox.error","status":status,"code":code,"message":format!("{code}: {KEY}"),
        "error":{"code":code,"message":code,"status":status},"requestId":"req_1"})
}

#[test]
fn runs_with_a_lease_key_and_pinned_host_then_deletes_and_books_boats_seconds() {
    let boat = FakeBoat::start();
    boat.with(|b| {
        b.ready_after = 2;
        b.deletion_polls = 2;
        b.wall_seconds = Some(42.4);
    });
    let w = world(&boat, "offer.size=\"large\"", "boat-team");
    let dest = w.root.join("fetched");
    let out = run(&w, 17, &["--fetch", "out", "--out", dest.to_str().unwrap(), "--", "cat a.txt; env > out; exit 17"]);
    assert_eq!(text(&out.stdout), "a1\n");
    let run_id = id(&w);

    // One create, with the claim's name as idempotency key, its labels and
    // boat's own expiry no later than the reservation's.
    let creates = boat.with(|b| b.creates.clone());
    assert_eq!(creates.len(), 1);
    let (body, key) = &creates[0];
    assert_eq!(key.as_deref(), body["name"].as_str());
    assert!(body["name"].as_str().unwrap().starts_with("xt-"));
    assert_eq!(body["type"], "large");
    assert_eq!(body["labels"], json!({"crosstown/lease": run_id, "crosstown/account": "team"}));
    let ttl = body["ttlSeconds"].as_u64().unwrap();
    assert!((60..=20 * 60).contains(&ttl), "{ttl}");

    // Deleted with the confirmation header, counted only after the operation.
    let calls = boat.with(|b| b.calls.clone());
    let delete = calls.iter().position(|c| c.starts_with("DELETE /api/v1/sandboxes/bx_")).unwrap();
    let polls: Vec<_> =
        calls.iter().enumerate().filter(|(_, c)| c.starts_with("GET /api/v1/deletion-operations/")).collect();
    // Three polls to completion, then one more behind boat's 404.
    assert_eq!(polls.len(), 4);
    assert!(polls[0].0 > delete);
    let gone = calls.iter().rposition(|c| c.starts_with("GET /api/v1/sandboxes/bx_") && !c.contains("usage")).unwrap();
    assert!(gone > polls[2].0 && gone < polls[3].0);
    assert!(calls.last().unwrap().ends_with("/usage"));
    assert!(boat.with(|b| b.live.is_empty() && b.deleted.len() == 1));

    // boat's 84.8 billable seconds are 43 wall seconds at twice the rate.
    let rows = ledger(&w);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["seconds"], 43);
    assert_eq!(rows[0]["provider"], "boat-team");
    assert_eq!(free(&w), 1);

    // Each SSH call used the same lease key, which went with the lease.
    let keys = fs::read_to_string(w.root.join("seen-keys")).unwrap();
    let first = keys.lines().next().unwrap();
    assert!(keys.lines().count() >= 3 && keys.lines().all(|k| k == first));
    assert!(!Path::new(first).exists() && !Path::new(first).parent().unwrap().exists());
    let registered = boat.with(|b| b.deleted.values().next().unwrap().ssh_keys.clone());
    assert!(registered.len() >= 2 && registered.iter().all(|k| k == &registered[0]));
    assert!(registered[0].starts_with("ssh-ed25519 "));

    // The API key reaches boat's origin and nothing else.
    assert!(boat.with(|b| b.auths.iter().all(|a| a == &format!("Bearer {KEY}"))));
    let env = fs::read_to_string(dest.join("out")).unwrap();
    assert!(env.contains("PATH="));
    assert!(!env.contains("boat_") && !env.contains("BOAT_TOKEN"));
    assert!(!text(&out.stderr).contains(KEY));
    let record = record(&w, &run_id);
    assert!(!record.to_string().contains(KEY));
    assert!(!state_text(&w).contains(KEY));
    let machine = &record["record"]["provider"];
    assert_eq!(machine["ssh"]["port"], 22);
    assert_eq!(machine["ssh"]["allowed_fingerprints"].as_array().unwrap().len(), 1);
    assert!(!record.to_string().contains(&host_key(1)));
}

#[test]
fn a_lost_create_reply_makes_one_sandbox_that_only_cancel_deletes() {
    let boat = FakeBoat::start();
    boat.with(|b| b.drop_create_reply = true);
    let w = world(&boat, "offer.size=\"default\"", "boat-team");
    run(&w, 125, &["--", "echo never"]);
    let run_id = id(&w);
    assert_eq!(boat.with(|b| (b.creates.len(), b.live.len())), (1, 1));
    assert_eq!(free(&w), 0);
    assert!(ledger(&w).is_empty());
    // Found by name and labels, but only an explicit cancel deletes it.
    check(&w, 1, &["reconcile", &run_id]);
    check(&w, 1, &["sweep", "boat"]);
    assert_eq!(boat.count("DELETE"), 0);
    check(&w, 0, &["cancel", &run_id]);
    assert!(boat.with(|b| b.live.is_empty()));
    assert_eq!(boat.with(|b| b.creates.len()), 1);
    assert_eq!(free(&w), 1);
    assert_eq!(ledger(&w).len(), 1);
    let v = record(&w, &run_id);
    assert!(v["record"]["provider"]["machine"]["id"].as_str().unwrap().starts_with("bx_"));
}

#[test]
fn a_host_key_that_changes_during_startup_stops_delivery_and_deletes_the_sandbox() {
    let boat = FakeBoat::start();
    boat.with(|b| b.host_keys = [host_key(1), host_key(2)].into());
    let w = world(&boat, "offer.size=\"default\"", "boat-team");
    let out = run(&w, 125, &["--", "touch delivered"]);
    assert!(text(&out.stderr).contains("keys changed"), "{}", text(&out.stderr));
    assert!(!w.root.join("sandbox").exists() || fs::read_dir(w.root.join("sandbox")).unwrap().count() == 0);
    assert!(boat.with(|b| b.live.is_empty() && b.deleted.len() == 1));
    assert_eq!(ledger(&w).len(), 1);
    assert_eq!(free(&w), 1);
}

#[test]
fn an_unfinished_deletion_holds_the_charge_until_boat_completes_it() {
    let boat = FakeBoat::start();
    boat.with(|b| b.stall_operations = true);
    let w = world(&boat, "offer.size=\"default\"", "boat-team");
    let out = run(&w, 0, &["--", "echo ok"]);
    assert_eq!(text(&out.stdout), "ok\n");
    let run_id = id(&w);
    assert!(ledger(&w).is_empty());
    assert_eq!(free(&w), 0);
    let dispatch: Value =
        serde_json::from_slice(&fs::read(w.state.join("runs").join(&run_id).join("remote.json")).unwrap()).unwrap();
    let op = dispatch["machine"]["deletion"].clone();
    assert!(op.as_str().unwrap().starts_with("bdop_"), "{op}");
    // Still unfinished: nothing is counted and the slot stays held.
    check(&w, 1, &["reconcile", &run_id]);
    assert!(ledger(&w).is_empty());
    boat.with(|b| b.stall_operations = false);
    // A repeated delete returns the same operation, then counts once.
    check(&w, 0, &["cancel", &run_id]);
    check(&w, 0, &["reconcile", &run_id]);
    assert_eq!(boat.with(|b| b.operations.len()), 1);
    assert_eq!(ledger(&w).len(), 1);
    assert_eq!(free(&w), 1);
}

#[test]
fn a_full_size_falls_back_to_the_next_offer_and_waits_out_its_retry_after() {
    let boat = FakeBoat::start();
    let mut busy = envelope(503, "no_ready_machine");
    busy["retryAfterSeconds"] = 300.into();
    boat.with(|b| b.refuse.push_back((503, busy, None)));
    let w = world(&boat, "offer.size=\"large\"\nfallback_offers=[{size=\"default\"}]", "boat-team");
    let out = run(&w, 0, &["--", "echo ok"]);
    assert!(text(&out.stderr).contains("no_ready_machine"), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains(KEY));
    let types: Vec<Value> = boat.with(|b| b.creates.iter().map(|(c, _)| c["type"].clone()).collect());
    assert_eq!(types, ["large", "default"]);
    let first = record(&w, &id(&w));
    assert_eq!(first["record"]["provider"]["machine"]["offer_index"], 1);
    assert_eq!(ledger(&w).len(), 1);
    // The refused size isn't asked again until boat's retry-after passes.
    let out = run(&w, 0, &["--", "echo again"]);
    assert!(text(&out.stderr).contains("retry after"), "{}", text(&out.stderr));
    let types: Vec<Value> = boat.with(|b| b.creates.iter().map(|(c, _)| c["type"].clone()).collect());
    assert_eq!(types, ["large", "default", "default"]);
}

#[test]
fn an_account_wide_refusal_sends_the_next_group_placement_to_another_target() {
    let boat = FakeBoat::start();
    boat.with(|b| b.refuse.push_back((429, envelope(429, "rate_limited"), Some(120))));
    let w = world(&boat, "offer.size=\"default\"", "boat-team");
    // A second boat account with fewer included minutes ranks after the first.
    let cfg = fs::read_to_string(&w.config).unwrap();
    let (_, provider) = cfg.split_once("[providers.boat-team.machine]").unwrap();
    let second = format!("[providers.boat-two.machine]{provider}")
        .replace("[targets.boat]", "[targets.spare]")
        .replace("provider='boat-team'", "provider='boat-two'")
        .replace("account=\"team\"", "account=\"two\"")
        .replace("included_minutes=30", "included_minutes=12");
    fs::write(&w.config, format!("{cfg}\n{second}\n[groups]\nmixed=[\"spare\",\"boat\"]\n")).unwrap();
    // The refused run made nothing and costs nothing.
    let out = run(&w, 125, &["--", "echo never"]);
    assert!(text(&out.stderr).contains("no capacity on any provider offer"), "{}", text(&out.stderr));
    assert!(boat.with(|b| b.live.is_empty()));
    assert_eq!(free(&w), 1);
    let rows = ledger(&w);
    assert!(rows.iter().all(|r| r["seconds"] == 0), "{rows:?}");
    // Placement now skips boat without creating anything there.
    let out = check(&w, 0, &["run", "-t", "mixed", "--", "echo spare"]);
    assert_eq!(text(&out.stdout), "spare\n");
    let v = record(&w, &id(&w));
    assert_eq!(v["record"]["target"], "spare");
    assert!(
        v["record"]["placement"]["refused"]
            .as_array()
            .unwrap()
            .contains(&Value::from("boat has no capacity on any offer"))
    );
    let accounts: Vec<Value> =
        boat.with(|b| b.creates.iter().map(|(c, _)| c["labels"]["crosstown/account"].clone()).collect());
    assert_eq!(accounts, ["team", "two"]);
}

#[test]
fn billing_and_key_failures_say_what_to_fix_without_echoing_boat() {
    let boat = FakeBoat::start();
    boat.with(|b| b.refuse.push_back((402, envelope(402, "billing_required"), None)));
    let w = world(&boat, "offer.size=\"default\"", "boat-team");
    let out = run(&w, 125, &["--", "echo never"]);
    let err = text(&out.stderr);
    assert!(err.contains("needs a paid plan") && err.contains("billing_required"), "{err}");
    assert!(!err.contains(KEY));
    assert!(boat.with(|b| b.live.is_empty()));
    assert_eq!(free(&w), 1);

    let w = world(&boat, "offer.size=\"default\"", "boat-other");
    let out = w.xt(&["run", "-t", "boat", "--", "true"]).env("BOAT_TOKEN", "boat_revoked").output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    let err = text(&out.stderr);
    assert!(err.contains("401") && err.contains("BOAT_TOKEN"), "{err}");
    assert!(!err.contains("boat_revoked"));
    let out = w.xt(&["run", "-t", "boat", "--", "true"]).env("BOAT_TOKEN", "sk_live_x").output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("one boat_ key"));
    assert!(!text(&out.stderr).contains("sk_live_x"));
    assert_eq!(boat.with(|b| b.creates.len()), 1);
}

#[test]
fn a_stored_sign_in_replaces_the_environment_and_names_itself_when_rejected() {
    let boat = FakeBoat::start();
    let w = world(&boat, "offer.size=\"default\"", "boat-team");
    let login = format!(
        "\n[providers.boat-team.login]\ntoken_env=\"BOAT_TOKEN\"\nhelper=[\"/usr/bin/python3\",\"{}/fake-login-store.py\",\"{}\"]\n",
        tests().display(),
        w.root.display()
    );
    fs::write(&w.config, fs::read_to_string(&w.config).unwrap() + &login).unwrap();
    let store = |token: &str| {
        let mut child = w
            .xt(&["login", "boat-team", "--token-stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(token.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
    };
    store(KEY);
    let out = w.xt(&["run", "-t", "boat", "--", "echo signed-in"]).env_remove("BOAT_TOKEN").output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "signed-in\n");
    store("boat_expired");
    let out = w.xt(&["run", "-t", "boat", "--", "true"]).env("BOAT_TOKEN", KEY).output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("xt login boat-team --token-stdin"), "{}", text(&out.stderr));
}

#[test]
fn sweep_deletes_a_recorded_archived_orphan_and_reports_one_it_cannot_prove() {
    let boat = FakeBoat::start();
    boat.with(|b| {
        b.fail_deletes = 1;
        b.page = 1;
    });
    let w = world(&boat, "offer.size=\"default\"", "boat-team");
    run(&w, 0, &["--", "true"]);
    let run_id = id(&w);
    assert_eq!(free(&w), 0);
    // boat archived it at its expiry while nobody watched.
    boat.with(|b| b.live.values_mut().for_each(|s| s.state = "archived".into()));
    let stranger = boat.plant("xt-0123456789abcdef0123456789abcdef", "someone-else", "archived");
    boat.plant("their-own-sandbox", "unrelated", "running");
    let out = check(&w, 1, &["sweep", "boat"]);
    let report = text(&out.stdout);
    assert!(report.contains("xt-0123456789abcdef0123456789abcdef: ownership or completion unconfirmed"), "{report}");
    assert!(!report.contains("their-own-sandbox"));
    assert!(boat.with(|b| b.live.len() == 2 && b.live.contains_key(&stranger)));
    assert_eq!(free(&w), 1);
    assert_eq!(ledger(&w).len(), 1);
    assert!(boat.with(|b| b.calls.iter().any(|c| c.contains("cursor=c1"))));
    assert!(record(&w, &run_id)["record"]["charge"].is_object());
}

#[test]
fn boat_connector_contract() {
    let boat = FakeBoat::start();
    let w = world(&boat, "offer.size=\"default\"", "studio");
    common::conformance::check(&w, "boat", "host", "rented", |args| command(&w, args));
    assert!(boat.with(|b| b.live.is_empty()));
    assert_eq!(boat.with(|b| b.deleted.len()), 2);
    let rows = ledger(&w);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r["provider"] == "studio"));
}

#[test]
fn boat_result_bundle() {
    let boat = FakeBoat::start();
    let w = world(&boat, "offer.size=\"default\"", "boat-team");
    let provider = common::conformance::result_bundle(&w, "boat", "ssh", |args| command(&w, args));
    assert!(provider["machine"]["id"].as_str().unwrap().starts_with("bx_"));
    assert!(boat.with(|b| b.live.is_empty()));
}

#[test]
fn unsafe_configurations_are_refused_before_any_request() {
    let boat = FakeBoat::start();
    for (from, to) in [
        ("pinned_ssh=true", "pinned_ssh=false"),
        ("api_url=\"http://127.0.0.1", "api_url=\"http://198.51.100.1"),
        ("offer.size=\"default\"", "offer.size=\"huge\""),
        ("offer.size=\"default\"", "offer.region=\"eu\""),
        ("env=[\"BOAT_TOKEN\"]", "env=[\"BOAT_TOKEN\",\"OTHER\"]"),
        ("max_job_minutes=10", "max_job_minutes=10\nuser=\"root\""),
        ("max_job_minutes=10", "max_job_minutes=10\nwarm=1"),
    ] {
        let w = world(&boat, "offer.size=\"default\"", "boat-team");
        let cfg = fs::read_to_string(&w.config).unwrap();
        assert!(cfg.contains(from));
        fs::write(&w.config, cfg.replacen(from, to, 1)).unwrap();
        let out = command(&w, &["--", "true"]).output().unwrap();
        assert_ne!(out.status.code(), Some(0), "{to}");
    }
    assert!(boat.with(|b| b.calls.is_empty()));
}
