//! The built-in aws driver against a loopback fake of EC2, SSM and
//! EventBridge Scheduler. The instance's SSH goes to the fake ssh, which runs
//! the job on this machine. No request leaves loopback.
mod common;
use common::{
    World,
    fake_aws::{AMI, FakeAws, KEY_ID, SECRET, SESSION, iso},
    text,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

const ROLE: &str = "arn:aws:iam::123456789012:role/crosstown-scheduler";
const EAST: &str = "offer.region=\"us-east-1\"\noffer.type=\"t3.micro\"\noffer.arch=\"x86_64\"";
const TWO: &str = "offer.region=\"us-east-1\"\noffer.type=\"t3.micro\"\noffer.arch=\"x86_64\"\n\
                   fallback_offers=[{region=\"eu-west-1\",type=\"t3.micro\",arch=\"x86_64\"}]";

fn tests() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

/// An EC2 target whose SSH wrapper insists on the lease's own login key, the
/// host key the instance was given, and no AWS credential anywhere.
fn world(aws: &FakeAws, offers: &str, provider: &str) -> World {
    let w = World::new("");
    let root = w.root.display();
    fs::create_dir_all(w.root.join("home")).unwrap();
    aws.with(|a| a.files = Some(w.root.clone()));
    let wrapper = w.root.join("aws-ssh");
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/sh
set -eu
[ -z "${{AWS_ACCESS_KEY_ID:-}}${{AWS_SECRET_ACCESS_KEY:-}}${{AWS_SESSION_TOKEN:-}}" ] || exit 78
case "$*" in *{KEY_ID}*|*{SECRET}*) exit 79 ;; esac
case "$*" in
  *StrictHostKeyChecking=yes*ControlPath=none*ForwardAgent=no*ClearAllForwardings=yes*) ;;
  *) exit 77 ;;
esac
case "$*" in *"-F /dev/null"*"GlobalKnownHostsFile=/dev/null"*"IdentitiesOnly=yes -i "*"-p 22 crosstown@203.0.113.10"*) ;; *) exit 81 ;; esac
key= file= next=
for arg in "$@"; do
  [ "$next" = i ] && key=$arg
  next=
  [ "$arg" = -i ] && next=i
  case "$arg" in UserKnownHostsFile=*) file=${{arg#*=}} ;; esac
done
test -f "$key" && test "$(ls -ld "$key" | cut -c1-10)" = -rw------- || exit 82
test "$(ls -ld "$(dirname "$key")" | cut -c1-10)" = drwx------ || exit 82
if ! grep -qF "$(cut -d' ' -f1-2 '{root}/machine-host-key')" "$file"; then
  echo "Host key verification failed." >&2
  exit 255
fi
test "$(ssh-keygen -y -f "$key" | cut -d' ' -f1-2)" = "$(cut -d' ' -f1-2 '{root}/machine-login-key')" || exit 83
echo "$key" >> '{root}/seen-keys'
exec '{}/fake-ssh' "$@"
"#,
            tests().display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let spec = format!(
        r#"
[providers.{provider}.machine]
driver="aws"
account="team"
env=["AWS_ACCESS_KEY_ID","AWS_SECRET_ACCESS_KEY","AWS_SESSION_TOKEN"]
pinned_ssh=true
dirty_tree=true
api_url="{}"
scheduler_role="{ROLE}"

[targets.ec2]
kind="external"
{}
work_dir="{root}/instance"
ssh=["{}"]
max_job_minutes=10
included_minutes=30
minute_rate=1.5
{offers}
auto=false
"#,
        aws.url,
        if provider == "studio" { String::new() } else { format!("provider='{provider}'") },
        wrapper.display(),
    );
    fs::write(&w.config, fs::read_to_string(&w.config).unwrap() + &spec).unwrap();
    w
}

/// xt with a temporary HOME and only the fixture's keys.
fn bare(w: &World, args: &[&str]) -> Command {
    let mut c = w.xt(args);
    c.env("HOME", w.root.join("home"));
    for var in [
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
        "AWS_SHARED_CREDENTIALS_FILE",
    ] {
        c.env_remove(var);
    }
    c
}

fn client(w: &World, args: &[&str]) -> Command {
    let mut c = bare(w, args);
    c.env("AWS_ACCESS_KEY_ID", KEY_ID).env("AWS_SECRET_ACCESS_KEY", SECRET);
    c
}

fn command(w: &World, args: &[&str]) -> Command {
    let mut c = client(w, &["run", "-t", "ec2"]);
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
    v["targets"].as_array().unwrap().iter().find(|t| t["name"] == "ec2").unwrap()["free_slots"]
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

fn position(aws: &FakeAws, needle: &str) -> usize {
    aws.with(|a| a.calls.iter().position(|c| c.contains(needle))).unwrap_or_else(|| panic!("no call {needle}"))
}

fn states(aws: &FakeAws) -> Vec<String> {
    aws.with(|a| a.instances.values().map(|i| i.state.clone()).collect())
}

#[test]
fn runs_with_a_lease_key_and_pinned_host_key_then_terminates_and_books_a_minute() {
    let aws = FakeAws::start();
    aws.with(|a| {
        a.ready_after = 2;
        a.terminate_polls = 2;
    });
    let w = world(&aws, EAST, "aws-team");
    let dest = w.root.join("fetched");
    let out = run(&w, 17, &["--fetch", "out", "--out", dest.to_str().unwrap(), "--", "cat a.txt; env > out; exit 17"]);
    assert_eq!(text(&out.stdout), "a1\n");
    let run_id = id(&w);
    assert!(aws.with(|a| a.unsigned.is_empty()), "{:?}", aws.with(|a| a.unsigned.clone()));

    // One launch, named and tokened by the claim, tagged on instance and volume,
    // ended by its own power-off and IMDSv2 only.
    let (instance, params) = aws.with(|a| {
        assert_eq!(a.instances.len(), 1);
        let i = a.instances.values().next().unwrap().clone();
        (i.clone(), i.params)
    });
    assert_eq!(aws.count("RunInstances"), 1);
    let name = params["ClientToken"].clone();
    assert!(name.starts_with("xt-") && name.len() == 35);
    let tags = |n: u32| -> BTreeMap<String, String> {
        (1..=4)
            .map(|t| {
                (
                    params[&format!("TagSpecification.{n}.Tag.{t}.Key")].clone(),
                    params[&format!("TagSpecification.{n}.Tag.{t}.Value")].clone(),
                )
            })
            .collect()
    };
    assert_eq!(params["TagSpecification.1.ResourceType"], "instance");
    assert_eq!(params["TagSpecification.2.ResourceType"], "volume");
    assert_eq!(tags(1), tags(2));
    assert_eq!(tags(1)["Name"], name);
    assert_eq!(tags(1)["crosstown:lease"], run_id);
    assert_eq!(tags(1)["crosstown:account"], "team");
    assert_eq!(params["InstanceInitiatedShutdownBehavior"], "terminate");
    assert_eq!(params["MetadataOptions.HttpTokens"], "required");
    assert_eq!(params["ImageId"], AMI);
    assert_eq!(params["InstanceType"], "t3.micro");
    assert!(aws.count("ssm us-east-1 /aws/service/canonical/ubuntu/server/26.04/stable/current/amd64/") == 1);
    // SSH opens to this machine's address only.
    let group = aws.with(|a| a.security["us-east-1"].clone());
    assert_eq!(params["SecurityGroupId.1"], group.0);
    assert_eq!(group.1["crosstown:account"], "team");
    assert_eq!(group.2, ["198.51.100.7/32"]);

    // The provider's guard: a one-time schedule at the claim's expiry that
    // terminates exactly this instance, made after the launch.
    let created = aws.with(|a| a.created.clone());
    assert_eq!(created.len(), 1);
    let (region, schedule, body) = &created[0];
    assert_eq!((region.as_str(), schedule), ("us-east-1", &name));
    let expires = tags(1)["crosstown:expires-at"].clone();
    assert_eq!(body["ScheduleExpression"], format!("at({})", expires.trim_end_matches('Z')));
    assert_eq!(body["ScheduleExpressionTimezone"], "UTC");
    assert_eq!(body["FlexibleTimeWindow"]["Mode"], "OFF");
    assert_eq!(body["ActionAfterCompletion"], "DELETE");
    assert_eq!(body["GroupName"], "crosstown");
    assert_eq!(body["ClientToken"], name.as_str());
    assert_eq!(body["Target"]["Arn"], "arn:aws:scheduler:::aws-sdk:ec2:terminateInstances");
    assert_eq!(body["Target"]["RoleArn"], ROLE);
    let input: Value = serde_json::from_str(body["Target"]["Input"].as_str().unwrap()).unwrap();
    assert_eq!(input["InstanceIds"], serde_json::json!([instance.id]));
    assert_eq!(body["Description"], format!("Crosstown account=team lease={run_id} instance={}", instance.id));
    assert!(position(&aws, "RunInstances") < position(&aws, "POST /schedules/"));
    // The machine's guard powers off at the same expiry, as root, at every boot.
    let started = instance.launched;
    let user_data = &instance.user_data;
    let end: u64 = user_data.split("end=").nth(1).unwrap().split(';').next().unwrap().parse().unwrap();
    assert_eq!(iso(end).replace(".000Z", "Z"), expires);
    assert!((started + 9 * 60..=started + 10 * 60 + 5).contains(&end), "{end} {started}");
    assert!(user_data.contains("bootcmd:") && user_data.contains("systemctl poweroff"));
    assert!(!user_data.contains(SECRET) && !user_data.contains(KEY_ID) && !user_data.contains("sudo"));

    // Terminated, then its schedule deleted, then shown terminated with no
    // schedule left: only then is it absent.
    assert_eq!(states(&aws), ["terminated"]);
    assert!(aws.with(|a| a.schedules.is_empty()));
    let terminate = position(&aws, "TerminateInstances");
    let delete = position(&aws, "DELETE /schedules/");
    let last_describe = aws.with(|a| a.calls.iter().rposition(|c| c.contains("DescribeInstances")).unwrap());
    assert!(terminate < delete && delete < last_describe);
    assert!(aws.with(|a| a.calls.last().unwrap().contains("GET /schedules/")));

    // A few seconds' work costs EC2's one-minute minimum.
    let rows = ledger(&w);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["seconds"], 60);
    assert_eq!(rows[0]["provider"], "aws-team");
    assert_eq!(free(&w), 1);

    // Each SSH call used the same lease key, which went with the lease.
    let keys = fs::read_to_string(w.root.join("seen-keys")).unwrap();
    let first = keys.lines().next().unwrap();
    assert!(keys.lines().count() >= 3 && keys.lines().all(|k| k == first));
    assert!(!Path::new(first).exists() && !Path::new(first).parent().unwrap().exists());

    // The credentials sign requests and appear nowhere else.
    assert!(aws.with(|a| a.wire.iter().all(|r| !r.contains(SECRET))));
    let env = fs::read_to_string(dest.join("out")).unwrap();
    assert!(env.contains("PATH=") && !env.contains("AWS_") && !env.contains(KEY_ID));
    for output in [text(&out.stderr), record(&w, &run_id).to_string(), state_text(&w)] {
        assert!(!output.contains(SECRET) && !output.contains(KEY_ID));
    }
    let record = record(&w, &run_id);
    let machine = &record["record"]["provider"];
    assert_eq!(machine["ssh"]["port"], 22);
    assert_eq!(machine["ssh"]["allowed_fingerprints"].as_array().unwrap().len(), 1);
    assert_eq!(machine["machine"]["id"], instance.id.as_str());
    assert!(!state_text(&w).contains("OPENSSH PRIVATE KEY"));
}

#[test]
fn a_lost_launch_reply_makes_one_instance_that_recovery_guards_and_only_cancel_ends() {
    let aws = FakeAws::start();
    aws.with(|a| a.drop_run_reply = true);
    let w = world(&aws, EAST, "aws-team");
    run(&w, 125, &["--", "echo never"]);
    let run_id = id(&w);
    assert_eq!(aws.count("RunInstances"), 1);
    assert!(matches!(states(&aws).as_slice(), [s] if s == "pending" || s == "running"));
    // The creating xt never made the schedule. Recovery finds the instance by
    // its ClientToken and adds the guard, but doesn't end it.
    assert!(aws.with(|a| a.schedules.is_empty()));
    assert_eq!(free(&w), 0);
    let out = check(&w, 1, &["reconcile", &run_id]);
    assert!(text(&out.stderr).contains("had no expiry schedule"), "{}", text(&out.stderr));
    let instance = aws.with(|a| a.instances.keys().next().unwrap().clone());
    let created = aws.with(|a| a.created.clone());
    assert_eq!(created.len(), 1);
    assert!(created[0].2["Target"]["Input"].as_str().unwrap().contains(&instance));
    check(&w, 1, &["sweep", "ec2"]);
    assert_eq!(aws.count("TerminateInstances"), 0);
    assert_eq!(states(&aws), ["running"]);
    check(&w, 0, &["cancel", &run_id]);
    assert_eq!(states(&aws), ["terminated"]);
    assert!(aws.with(|a| a.schedules.is_empty()));
    assert_eq!(aws.count("RunInstances"), 1);
    assert_eq!(free(&w), 1);
    assert_eq!(ledger(&w).len(), 1);
    let v = record(&w, &run_id);
    assert_eq!(v["record"]["provider"]["machine"]["id"], instance.as_str());
}

#[test]
fn an_instance_whose_schedule_cannot_be_made_is_terminated_and_the_run_fails() {
    let aws = FakeAws::start();
    aws.with(|a| a.deny.push("POST schedules".into()));
    let w = world(&aws, EAST, "aws-team");
    let out = run(&w, 125, &["--", "touch delivered"]);
    let err = text(&out.stderr);
    assert!(err.contains("expiry schedule couldn't be created") && err.contains("AccessDeniedException"), "{err}");
    assert!(!err.contains(KEY_ID) && !err.contains(SECRET));
    assert!(!w.root.join("instance").exists() || fs::read_dir(w.root.join("instance")).unwrap().count() == 0);
    assert_eq!(states(&aws), ["terminated"]);
    assert!(aws.with(|a| a.schedules.is_empty() && a.created.is_empty()));
    assert!(position(&aws, "POST /schedules/") < position(&aws, "TerminateInstances"));
    let rows = ledger(&w);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["seconds"], 60);
    assert_eq!(free(&w), 1);
}

#[test]
fn a_schedule_left_after_termination_is_deleted_by_reconcile_before_settling() {
    let aws = FakeAws::start();
    aws.with(|a| a.deny.push("DELETE schedules".into()));
    let w = world(&aws, EAST, "aws-team");
    let out = run(&w, 0, &["--", "echo ok"]);
    assert_eq!(text(&out.stdout), "ok\n");
    assert!(text(&out.stderr).contains("release unconfirmed"), "{}", text(&out.stderr));
    let run_id = id(&w);
    // Terminated, but the guard is still there: nothing is counted yet.
    assert_eq!(states(&aws), ["terminated"]);
    assert_eq!(aws.with(|a| a.schedules.len()), 1);
    assert!(ledger(&w).is_empty());
    assert_eq!(free(&w), 0);
    check(&w, 0, &["reconcile", &run_id]);
    assert!(aws.with(|a| a.schedules.is_empty()));
    assert_eq!(ledger(&w).len(), 1);
    assert_eq!(free(&w), 1);
    assert_eq!(aws.count("RunInstances"), 1);
}

#[test]
fn a_host_key_other_than_the_one_launched_stops_delivery_and_terminates() {
    let aws = FakeAws::start();
    aws.with(|a| a.wrong_host_key = true);
    let w = world(&aws, EAST, "aws-team");
    let out = run(&w, 125, &["--", "touch delivered"]);
    assert!(text(&out.stderr).contains("host key verification failed"), "{}", text(&out.stderr));
    assert!(!w.root.join("instance").exists() || fs::read_dir(w.root.join("instance")).unwrap().count() == 0);
    assert_eq!(states(&aws), ["terminated"]);
    assert!(aws.with(|a| a.schedules.is_empty()));
    assert_eq!(ledger(&w).len(), 1);
    assert_eq!(free(&w), 1);
}

#[test]
fn no_capacity_moves_to_the_next_region_and_limits_cool_down() {
    let aws = FakeAws::start();
    aws.with(|a| a.refuse.push_back((500, "InsufficientInstanceCapacity")));
    let w = world(&aws, TWO, "aws-team");
    let out = run(&w, 0, &["--", "echo ok"]);
    assert!(text(&out.stderr).contains("InsufficientInstanceCapacity"), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains(KEY_ID));
    assert_eq!(text(&out.stdout), "ok\n");
    let runs: Vec<String> = aws.with(|a| a.calls.iter().filter(|c| c.ends_with("RunInstances")).cloned().collect());
    assert_eq!(runs, ["ec2 us-east-1 RunInstances", "ec2 eu-west-1 RunInstances"]);
    assert_eq!(record(&w, &id(&w))["record"]["provider"]["machine"]["offer_index"], 1);
    assert_eq!(ledger(&w).len(), 1);

    // The full region isn't asked again yet. A vCPU limit in the other one
    // leaves no offer, at no cost.
    aws.with(|a| a.refuse.push_back((400, "VcpuLimitExceeded")));
    let out = run(&w, 125, &["--", "echo never"]);
    let err = text(&out.stderr);
    assert!(err.contains("retry after") && err.contains("VcpuLimitExceeded"), "{err}");
    assert!(err.contains("no capacity on any provider offer"), "{err}");
    assert_eq!(aws.count("RunInstances"), 3);
    assert_eq!(free(&w), 1);
    // Both cool down: nothing is launched until they pass.
    let out = run(&w, 125, &["--", "echo never"]);
    assert!(text(&out.stderr).contains("retry after"), "{}", text(&out.stderr));
    assert_eq!(aws.count("RunInstances"), 3);
    let rows = ledger(&w);
    assert_eq!(rows.len(), 3);
    assert!(rows[1..].iter().all(|r| r["seconds"] == 0), "{rows:?}");
    assert_eq!(aws.with(|a| a.instances.len()), 1);
}

#[test]
fn sweep_ends_a_recorded_orphan_in_either_region_and_reports_what_it_cannot_prove() {
    let aws = FakeAws::start();
    aws.with(|a| {
        a.deny.push("TerminateInstances".into());
        a.page = 1;
    });
    let w = world(&aws, TWO, "aws-team");
    run(&w, 0, &["--", "true"]);
    let run_id = id(&w);
    assert_eq!(free(&w), 0);
    assert_eq!(states(&aws), ["running"]);
    let stranger = aws.plant("eu-west-1", "xt-0123456789abcdef0123456789abcdef", "team", "someone-else");
    let theirs = aws.plant("us-east-1", "their-own-instance", "team", "unrelated");
    aws.plant_schedule("us-east-1", "xt-fedcba9876543210fedcba9876543210", "team", "i-0abc00000000000ff");
    aws.plant_schedule("us-east-1", "xt-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "other", "i-0abc00000000000fe");
    let out = check(&w, 1, &["sweep", "ec2"]);
    let report = text(&out.stdout);
    assert!(report.contains(&format!("run {run_id} reconciled")), "{report}");
    assert!(report.contains("xt-0123456789abcdef0123456789abcdef: ownership or completion unconfirmed"), "{report}");
    assert!(report.contains("xt-fedcba9876543210fedcba9876543210: ownership or completion unconfirmed"), "{report}");
    assert!(!report.contains("their-own") && !report.contains("xt-aaaa"), "{report}");
    // Listed by tag and schedule group in both regions, a page at a time.
    for region in ["us-east-1", "eu-west-1"] {
        assert!(aws.count(&format!("ec2 {region} DescribeInstances")) > 0);
        assert!(aws.count(&format!("scheduler {region} GET /schedules")) > 0);
    }
    // Only the recorded instance ended. Planted ones are untouched.
    aws.with(|a| {
        assert_eq!(a.instances[&stranger].state, "running");
        assert_eq!(a.instances[&theirs].state, "running");
        assert_eq!(a.schedules.len(), 2);
        assert_eq!(a.instances.values().filter(|i| i.state == "terminated").count(), 1);
        assert_eq!(a.calls.iter().filter(|c| c.contains("TerminateInstances")).count(), 2);
    });
    assert_eq!(free(&w), 1);
    assert_eq!(ledger(&w).len(), 1);
}

#[test]
fn keys_come_from_a_stored_sign_in_a_session_or_a_profile_and_failures_say_what_to_fix() {
    let aws = FakeAws::start();
    let w = world(&aws, EAST, "aws-team");

    // A stored sign-in replaces the environment.
    let login = format!(
        "\n[providers.aws-team.login]\ntoken_env=\"AWS_SECRET_ACCESS_KEY\"\nhelper=[\"/usr/bin/python3\",\"{}/fake-login-store.py\",\"{}\"]\n",
        tests().display(),
        w.root.display()
    );
    let base = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, base.clone() + &login).unwrap();
    let store = |token: &str| {
        let mut child = bare(&w, &["login", "aws-team", "--token-stdin"])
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
    store(&format!("{KEY_ID}:{SECRET}"));
    let out = bare(&w, &["run", "-t", "ec2", "--", "echo signed-in"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "signed-in\n");
    store(&format!("{KEY_ID}:wJalrXUtnFEMI/K7MDENG/bPxRfiCYREVOKEDKEY"));
    let out = client(&w, &["run", "-t", "ec2", "--", "true"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    let err = text(&out.stderr);
    assert!(err.contains("rejected the credentials") && err.contains("xt login aws-team --token-stdin"), "{err}");
    assert!(!err.contains("REVOKEDKEY") && !err.contains(KEY_ID));

    // Temporary keys carry their session token on every request.
    fs::write(&w.config, &base).unwrap();
    aws.with(|a| {
        a.session = true;
        a.tokens.clear();
    });
    let out =
        client(&w, &["run", "-t", "ec2", "--", "echo session"]).env("AWS_SESSION_TOKEN", SESSION).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(aws.with(|a| !a.tokens.is_empty() && a.tokens.iter().all(|t| *t)));
    assert!(!state_text(&w).contains(SESSION));
    aws.with(|a| a.session = false);

    // A profile's static keys, from the temporary HOME only.
    fs::write(
        &w.config,
        base.replace(&format!("scheduler_role=\"{ROLE}\""), &format!("scheduler_role=\"{ROLE}\"\nprofile=\"ci\"")),
    )
    .unwrap();
    fs::create_dir_all(w.root.join("home/.aws")).unwrap();
    fs::write(
        w.root.join("home/.aws/credentials"),
        format!("[default]\naws_access_key_id = AKIAOTHERKEY00000000\naws_secret_access_key = other\n\n[ci]\naws_access_key_id = {KEY_ID}\naws_secret_access_key = {SECRET}\n"),
    )
    .unwrap();
    let out = bare(&w, &["run", "-t", "ec2", "--", "echo profile"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "profile\n");

    // Nothing to sign with, or the wrong key: a clear failure, no echo, no launch.
    fs::write(&w.config, &base).unwrap();
    let launched = aws.count("RunInstances");
    let out = bare(&w, &["run", "-t", "ec2", "--", "true"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("no AWS credentials"), "{}", text(&out.stderr));
    let out = bare(&w, &["run", "-t", "ec2", "--", "true"])
        .env("AWS_ACCESS_KEY_ID", KEY_ID)
        .env("AWS_SECRET_ACCESS_KEY", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYWRONGKEYXX")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    let err = text(&out.stderr);
    assert!(err.contains("rejected the credentials") && err.contains("AWS_ACCESS_KEY_ID"), "{err}");
    assert!(!err.contains("WRONGKEY") && !err.contains(KEY_ID));
    assert_eq!(aws.count("RunInstances"), launched);
    assert!(
        aws.with(|a| a
            .wire
            .iter()
            .all(|r| !r.contains(SECRET) && !r.contains("WRONGKEY") && !r.contains("REVOKEDKEY")))
    );
    assert!(states(&aws).iter().all(|s| s == "terminated"));
}

#[test]
fn without_an_address_ssh_opens_only_through_an_existing_rule() {
    let aws = FakeAws::start();
    aws.with(|a| a.checkip = None);
    let w = world(&aws, EAST, "aws-team");
    let out = run(&w, 125, &["--", "true"]);
    let err = text(&out.stderr);
    assert!(err.contains("public IPv4 address") && err.contains("TCP 22"), "{err}");
    assert_eq!(aws.count("RunInstances"), 0);
    assert_eq!(ledger(&w)[0]["seconds"], 0);
    // Never 0.0.0.0/0: the group stays closed until the member adds a rule.
    assert!(aws.with(|a| a.security["us-east-1"].2.is_empty()));
    aws.with(|a| a.security.get_mut("us-east-1").unwrap().2.push("192.0.2.0/24".into()));
    let out = run(&w, 0, &["--", "echo ok"]);
    assert!(text(&out.stderr).contains("existing SSH rules"), "{}", text(&out.stderr));
    assert!(aws.with(|a| a.security["us-east-1"].2 == ["192.0.2.0/24"]));
}

#[test]
fn ec2_connector_contract() {
    let aws = FakeAws::start();
    let w = world(&aws, EAST, "studio");
    common::conformance::check(&w, "ec2", "host", "rented", |args| command(&w, args));
    assert!(states(&aws).iter().all(|s| s == "terminated"));
    assert!(aws.with(|a| a.schedules.is_empty()));
    assert_eq!(aws.count("RunInstances"), 2);
    let rows = ledger(&w);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r["provider"] == "studio"));
}

#[test]
fn ec2_result_bundle() {
    let aws = FakeAws::start();
    let w = world(&aws, EAST, "aws-team");
    let provider = common::conformance::result_bundle(&w, "ec2", "ssh", |args| command(&w, args));
    assert!(provider["machine"]["id"].as_str().unwrap().starts_with("i-"));
    assert!(states(&aws).iter().all(|s| s == "terminated"));
}

#[test]
fn unsafe_configurations_are_refused_before_any_request() {
    let aws = FakeAws::start();
    for (from, to) in [
        ("pinned_ssh=true", "pinned_ssh=false"),
        ("api_url=\"http://127.0.0.1", "api_url=\"http://198.51.100.1"),
        ("offer.region=\"us-east-1\"", "offer.region=\"cn-north-1\""),
        ("offer.region=\"us-east-1\"", "offer.region=\"us-gov-west-1\""),
        ("offer.type=\"t3.micro\"", "offer.type=\"mac2.metal\""),
        ("offer.arch=\"x86_64\"", "offer.arch=\"sparc\""),
        ("offer.arch=\"x86_64\"", "offer.arch=\"x86_64\"\narch=\"arm64\""),
        ("offer.arch=\"x86_64\"", "offer.arch=\"x86_64\"\noffer.size=\"large\""),
        ("offer.arch=\"x86_64\"", "offer.arch=\"x86_64\"\noffer.ami=\"ami-latest\""),
        (&format!("scheduler_role=\"{ROLE}\""), ""),
        (&format!("scheduler_role=\"{ROLE}\""), "scheduler_role=\"arn:aws:iam::123:role/x\""),
        (&format!("scheduler_role=\"{ROLE}\""), &format!("scheduler_role=\"{ROLE}\"\nprofile=\"../x\"")),
        ("\"AWS_SESSION_TOKEN\"]", "\"AWS_SESSION_TOKEN\",\"OTHER\"]"),
        ("minute_rate=1.5\n", ""),
        ("minute_rate=1.5", "minute_rate=1.5\nprice_per_minute=0.01"),
        ("max_job_minutes=10", "max_job_minutes=10\nuser=\"root\""),
        ("max_job_minutes=10", "max_job_minutes=10\nwarm=1"),
    ] {
        let w = world(&aws, EAST, "aws-team");
        let cfg = fs::read_to_string(&w.config).unwrap();
        assert!(cfg.contains(from), "{from}");
        fs::write(&w.config, cfg.replacen(from, to, 1)).unwrap();
        let out = command(&w, &["--", "true"]).output().unwrap();
        assert_ne!(out.status.code(), Some(0), "{to}");
    }
    // scheduler_role and profile belong to the aws driver only.
    let w = World::new("");
    let cfg = format!(
        "{}\n[providers.p.machine]\naccount=\"a\"\nprotocol=[\"/bin/true\"]\nscheduler_role=\"{ROLE}\"\n\
         [targets.x]\nkind=\"external\"\nprovider='p'\nwork_dir=\"/tmp/x\"\nmax_job_minutes=10\nincluded_minutes=30\n",
        fs::read_to_string(&w.config).unwrap()
    );
    fs::write(&w.config, cfg).unwrap();
    let out = w.xt(&["targets", "--json"]).output().unwrap();
    assert!(text(&out.stderr).contains("scheduler_role and profile are for the aws driver"), "{}", text(&out.stderr));
    assert!(aws.with(|a| a.wire.is_empty()));
}
