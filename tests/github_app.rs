mod common;
use common::{World, fake_github::FakeGithub, git, text};
use serde_json::json;
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::symlink,
    path::Path,
    process::{Command, Output, Stdio},
};

fn app(mode: &'static str) -> (World, FakeGithub) {
    let w = World::new("");
    let runs = w.root.join("project.git");
    git(&w.root, &["init", "-q", "--bare", runs.to_str().unwrap()]);
    git(&w.repo, &["remote", "add", "origin", "git@github.com:O/R.git"]);
    let server = FakeGithub::start(&runs, mode);
    let key = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/oci-test-key.pem");
    let mut cfg = fs::read_to_string(&w.config).unwrap();
    cfg.push_str(&format!(
        r#"
[providers.builds.github_app]
client_id="Iv1.fixture"
installation_id=42
key_command=["/bin/cat","{}"]
[targets.ci]
kind="github"
provider="builds"
repo="o/r"
runs_on="ubuntu-latest"
api_url="{}"
push_url="{}"
auto=false
"#,
        key.display(),
        server.url,
        runs.display()
    ));
    fs::write(&w.config, cfg).unwrap();
    let workflow = xt(&w, &["setup", "github"]).output().unwrap();
    assert!(workflow.status.success(), "{}", text(&workflow.stderr));
    fs::write(w.root.join("fixture.yml"), workflow.stdout).unwrap();
    (w, server)
}

fn xt(w: &World, args: &[&str]) -> Command {
    let mut cmd = if let Some(bins) = std::env::var_os("XT_TEST_BINS") {
        let mut cmd = Command::new(Path::new(&bins).canonicalize().unwrap().join("xt"));
        cmd.args(args)
            .current_dir(&w.repo)
            .env("XT_CONFIG", &w.config)
            .env("XT_STATE_DIR", &w.state)
            .stdin(Stdio::null());
        cmd
    } else {
        w.xt(args)
    };
    cmd.env("XT_POLL_MS", "100").env_remove("GITHUB_TOKEN");
    cmd
}

fn call(w: &World, args: &[&str], code: i32) -> Output {
    let out = xt(w, args).output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{args:?}: {}", text(&out.stderr));
    for bytes in [&out.stdout, &out.stderr] {
        assert!(
            !text(bytes).contains("fixture-app-token")
                && !text(bytes).contains("PRIVATE KEY")
                && !text(bytes).contains("sensitive-error")
        );
    }
    out
}

fn no_branches(s: &FakeGithub) {
    assert_eq!(git(&s.runs_repo, &["for-each-ref", "--format=%(refname)"]), "");
}

#[test]
fn setup_checks_identity_creates_the_local_workflow_once_and_never_replaces_a_file() {
    let (w, s) = app("app");
    let hint = call(&w, &["setup", "github", "--target", "ci"], 0);
    assert!(text(&hint.stdout).contains("https://github.com/apps/crosstown-test/installations/new"));
    let args = ["setup", "github", "--target", "ci", "--write"];
    let path = w.repo.join(".github/workflows/xt.yml");
    call(&w, &args, 0);
    assert_eq!(fs::read(&path).unwrap(), fs::read(w.root.join("fixture.yml")).unwrap());
    assert!(text(&call(&w, &args, 0).stdout).contains("current"));
    fs::write(&path, "edited").unwrap();
    call(&w, &args, 125);
    assert_eq!(fs::read_to_string(&path).unwrap(), "edited");
    fs::rename(w.repo.join(".github"), w.root.join("protected")).unwrap();
    symlink(w.root.join("protected"), w.repo.join(".github")).unwrap();
    call(&w, &args, 125);
    assert!(s.seen(|v| v.token_requests.is_empty()));
    no_branches(&s);
}

#[test]
fn installation_token_is_project_scoped_shared_and_absent_from_the_job() {
    let (w, s) = app("app");
    let o = call(
        &w,
        &[
            "run",
            "-t",
            "ci",
            "--need",
            "cap:project_repository",
            "--",
            r#"test -z "$GITHUB_TOKEN$XT_GIT_TOKEN" && cat a.txt && exit 19"#,
        ],
        19,
    );
    assert_eq!(text(&o.stdout), "a1\n");
    s.seen(|v| {
        assert_eq!(v.app_checks, 1);
        assert_eq!(
            v.token_requests,
            vec![json!({"repositories":["r"],"permissions":{"contents":"write","actions":"write"}})]
        );
        assert_eq!(v.blob_with_auth, 0);
        assert_eq!(v.dispatches.len(), 1);
        let spec: serde_json::Value =
            serde_json::from_str(v.dispatches[0]["inputs"]["spec"].as_str().unwrap()).unwrap();
        let tip = spec["branch"].as_str().unwrap();
        assert_eq!(tip.len(), 40);
        assert!(tip.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!v.dispatches[0].to_string().contains("fixture-app-token"));
    });
    no_branches(&s);
    for run in fs::read_dir(w.state.join("runs")).unwrap().flatten() {
        for item in fs::read_dir(run.path()).unwrap().flatten().filter(|e| e.path().is_file()) {
            let data = fs::read(item.path()).unwrap();
            let content = String::from_utf8_lossy(&data);
            assert!(!content.contains("fixture-app-token") && !content.contains("BEGIN PRIVATE KEY"));
        }
    }
    let doctor = call(&w, &["doctor"], 0);
    assert!(text(&doctor.stdout).contains("GitHub App Iv1.fixture"));
    call(&w, &["sweep", "ci"], 0);
}

#[test]
fn wrong_project_and_unrelated_files_never_request_an_installation_token() {
    let (w, s) = app("app");
    git(&w.repo, &["remote", "set-url", "origin", "https://github.com/o/different.git"]);
    for args in [
        &["run", "-t", "ci", "--", "true"][..],
        &["run", "-t", "ci", "--files", "a.txt", "--dirty", "--", "true"],
        &["setup", "github", "--target", "ci", "--write"],
    ] {
        let o = call(&w, args, 125);
        assert!(text(&o.stderr).contains("origin"), "{}", text(&o.stderr));
    }
    assert!(!w.repo.join(".github").exists());
    assert_eq!(s.seen(|v| v.app_checks), 0);
    no_branches(&s);
}

#[test]
fn connection_checks_save_only_actionable_workflow_diagnoses() {
    for (mode, issue, guidance) in [
        ("app-denied", "repository_unavailable", "credential access"),
        ("app-public-after", "repository_public", "public"),
        ("app-invisible", "workflow_unavailable", "default branch"),
        ("app-disabled", "workflow_inactive", "inactive"),
        ("app-path", "workflow_path_mismatch", ".github/workflows"),
        ("app-unreadable", "workflow_unreadable", "Contents"),
        ("app-changed", "workflow_changed", "xt setup github"),
    ] {
        let (w, s) = app(mode);
        let result = call(&w, &["check-connection", "ci", "--json"], 1);
        let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(report["issue"], issue, "{report}");
        assert!(report["hint"].as_str().unwrap().contains(guidance));
        let list = call(&w, &["connections", "--json"], 0);
        let list: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
        let target = list["targets"].as_array().unwrap().iter().find(|t| t["name"] == "ci").unwrap();
        assert_eq!(target["last_check"], report);
        let saved = fs::read_to_string(w.state.join("checked-ci.json")).unwrap();
        assert!(!saved.contains("fixture-app-token") && !saved.contains("sensitive-error"));
        assert!(text(&call(&w, &["check-connection", "ci"], 1).stdout).contains(guidance));
        assert!(s.seen(|v| v.dispatches.is_empty()));
        no_branches(&s);
    }
}

#[test]
fn active_installation_and_matching_workflow_precede_upload() {
    for mode in [
        "app-refused",
        "app-malformed",
        "app-missing",
        "app-expired",
        "app-permissions",
        "app-other",
        "app-public",
        "app-public-after",
        "app-broad",
        "app-changed",
        "app-denied",
        "app-disabled",
    ] {
        let (w, s) = app(mode);
        call(&w, &["run", "-t", "ci", "--", "touch must-not-run"], 125);
        assert_eq!(s.seen(|v| v.token_requests.len()), 1, "{mode}");
        assert!(s.seen(|v| v.dispatches.is_empty()));
        no_branches(&s);
        assert_eq!(git(&s.runs_repo, &["count-objects"]), "0 objects, 0 kilobytes");
    }
}

#[test]
fn mismatched_installation_and_ambiguous_credentials_are_refused() {
    for mode in ["app-owner", "app-suspended"] {
        let (w, s) = app(mode);
        call(&w, &["run", "-t", "ci", "--", "true"], 125);
        assert_eq!(s.seen(|v| v.app_checks), 1);
        assert!(s.seen(|v| v.token_requests.is_empty()));
        no_branches(&s);
    }
    let (w, s) = app("app");
    let config = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, config.replace("installation_id=42", "installation_id=99")).unwrap();
    let err = call(&w, &["run", "-t", "ci", "--", "true"], 125);
    assert!(text(&err.stderr).contains("installation"));
    assert_eq!(s.seen(|v| v.token_requests.len()), 0);
    for extra in [
        "token_env='OTHER'",
        "token_command='false'",
        "workflow='../other.yml'",
        "assume_private='x'",
        "credential_hosts=['example.com']",
    ] {
        fs::write(&w.config, format!("{config}\n{extra}\n")).unwrap();
        call(&w, &["targets", "--json"], 125);
    }
    no_branches(&s);
}

#[test]
fn selected_files_use_the_enclosing_origin_and_release_the_temporary_ref() {
    let (w, s) = app("app");
    let o = call(&w, &["run", "-t", "ci", "--files", "a.txt", "--dirty", "--", "test ! -e c.txt && cat a.txt"], 0);
    assert_eq!(text(&o.stdout), "a1\n");
    no_branches(&s);
}

#[test]
fn a_lost_reply_never_repeats_the_dispatch() {
    let (w, s) = app("app-lost");
    let out = call(&w, &["run", "-t", "ci", "--", "echo once"], 0);
    assert_eq!(text(&out.stdout), "once\n");
    assert_eq!(s.seen(|v| v.dispatches.len()), 1);
    no_branches(&s);
}

#[test]
fn recovery_binds_the_project_app_installation_and_workflow_branch() {
    let (w, s) = app("app-reject-cancel");
    let mut child = xt(&w, &["run", "-t", "ci", "--", "true"]).stderr(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    assert!(lines.by_ref().any(|l| l.unwrap().contains("step: Run")));
    assert!(Command::new("kill").arg("-TERM").arg(child.id().to_string()).status().unwrap().success());
    assert_eq!(child.wait().unwrap().code(), Some(130));
    let id = s.seen(|v| v.dispatches[0]["inputs"]["run"].as_str().unwrap().to_owned());
    let cfg = fs::read_to_string(&w.config).unwrap();
    let checks = s.seen(|v| v.app_checks);
    for changed in [
        cfg.replace("Iv1.fixture", "Iv1.other"),
        cfg.replace("installation_id=42", "installation_id=43"),
        format!("{cfg}\nbranch='other'\n"),
        cfg.replace("o/r", "o/other"),
    ] {
        fs::write(&w.config, changed).unwrap();
        let err = call(&w, &["cancel", &id], 125);
        assert!(text(&err.stderr).contains("destination changed"), "{}", text(&err.stderr));
    }
    assert_eq!(s.seen(|v| v.app_checks), checks);
    assert_eq!(s.seen(|v| v.cancels.len()), 1);
    fs::write(&w.config, cfg).unwrap();
    s.finish_pending();
    call(&w, &["reconcile", &id], 0);
    assert!(s.seen(|v| v.app_checks) > checks);
    assert_eq!(s.seen(|v| (v.dispatches.len(), v.cancels.len())), (1, 1));
    no_branches(&s);
}

#[test]
fn production_configuration_rejects_custom_remotes_before_reading_a_key() {
    let (w, s) = app("app");
    let config = fs::read_to_string(&w.config)
        .unwrap()
        .lines()
        .filter(|line| {
            !line.starts_with("key_command=") && !line.starts_with("api_url=") && !line.starts_with("push_url=")
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&w.config, &config).unwrap();
    let out = call(&w, &["targets", "--json"], 0);
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ci = data["targets"].as_array().unwrap().iter().find(|t| t["name"] == "ci").unwrap();
    assert_eq!(ci["project_repository"], "o/r");
    assert!(!text(&out.stdout).contains("Iv1.fixture"));
    let err = call(&w, &["setup", "github", "--target", "ci", "--store-key"], 125);
    assert!(text(&err.stderr).contains("PEM"));
    for extra in [
        "api_url='https://api.github.com.example.org'",
        "api_url='http://127.0.0.1:3456'\npush_url='/tmp/test'",
        "push_url='https://github.com/o/r.git'",
        "push_token_env='FOO'",
    ] {
        fs::write(&w.config, format!("{config}\n{extra}\n")).unwrap();
        call(&w, &["targets", "--json"], 125);
    }
    assert_eq!(s.seen(|v| v.app_checks), 0);
}

#[test]
fn the_project_workflow_stays_out_of_the_snapshot_and_admission_precedes_signing() {
    let (w, s) = app("app");
    call(&w, &["setup", "github", "--target", "ci", "--write"], 0);
    git(&w.repo, &["add", ".github/workflows/xt.yml"]);
    git(&w.repo, &["commit", "-qm", "fixture workflow"]);
    let args = [
        "run",
        "-t",
        "ci",
        "--paid",
        "never",
        "--timeout",
        "5m",
        "--",
        "test ! -e .github/workflows/xt.yml && cat a.txt",
    ];
    let config = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, format!("{config}\nincluded_minutes=14\n")).unwrap();
    call(&w, &["left", "ci", "--timeout", "5m"], 2);
    call(&w, &args, 125);
    assert_eq!(s.seen(|v| v.app_checks), 0);
    fs::write(&w.config, format!("{config}\nincluded_minutes=15\n")).unwrap();
    call(&w, &["left", "ci", "--timeout", "5m"], 0);
    let output = call(&w, &args, 0);
    assert_eq!(text(&output.stdout), "a1\n");
    assert_eq!(s.seen(|v| v.dispatches.len()), 1);
    call(&w, &["left", "ci", "--timeout", "5m"], 2);
    no_branches(&s);
}

#[test]
fn tesser_recipe_routes_the_exact_runner_and_guards_the_shared_allowance() {
    let (w, s) = app("app");
    let base = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, base.split("[providers.builds.github_app]").next().unwrap()).unwrap();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/tesser-actions");
    let target = example.join("target.toml");
    let provider = example.join("provider.toml");
    call(
        &w,
        &[
            "add",
            "batch",
            "--from",
            target.to_str().unwrap(),
            "--provider-from",
            provider.to_str().unwrap(),
            "--dry-run",
        ],
        0,
    );
    let t = w.root.join("target.toml");
    let p = w.root.join("provider.toml");
    let body = fs::read_to_string(&target).unwrap().replace("example/project", "o/r");
    fs::write(&t, format!("{body}\napi_url='{}'\npush_url='{}'\n", s.url, s.runs_repo.display())).unwrap();
    let key = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/oci-test-key.pem");
    let shared = fs::read_to_string(&provider).unwrap().replace("Iv1.example", "Iv1.fixture");
    fs::write(&p, format!("{shared}\nkey_command=['/bin/cat','{}']\n", key.display())).unwrap();
    call(&w, &["add", "batch", "--from", t.to_str().unwrap(), "--provider-from", p.to_str().unwrap()], 0);
    let cfg = fs::read_to_string(&w.config).unwrap();
    let args = [
        "run",
        "-t",
        "batch",
        "--paid",
        "always",
        "--need",
        "pool=tesser",
        "--need",
        "arch:x64",
        "--need",
        "cap:project_repository",
        "--timeout",
        "5m",
        "--",
        "cat a.txt",
    ];
    call(&w, &["left", "batch", "--timeout", "5m"], 2);
    let err = call(&w, &args, 125);
    assert!(text(&err.stderr).contains("included minutes"), "{}", text(&err.stderr));
    assert_eq!(s.seen(|v| v.app_checks), 0);
    let enabled = cfg.replace("included_minutes = 0", "included_minutes = 15");
    assert_ne!(enabled, cfg);
    fs::write(&w.config, enabled.clone()).unwrap();
    call(&w, &["add", "other", "--from", t.to_str().unwrap()], 125);
    assert_eq!(fs::read_to_string(&w.config).unwrap(), enabled);
    let other = fs::read_to_string(&t).unwrap().replace("included_minutes = 0", "included_minutes = 15");
    fs::write(&t, other).unwrap();
    call(&w, &["add", "other", "--from", t.to_str().unwrap()], 0);
    let report = call(&w, &["targets", "--json"], 0);
    let data: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    let targets: Vec<_> = data["targets"].as_array().unwrap().iter().filter(|t| t["provider"] == "tesser").collect();
    assert_eq!(targets.len(), 2);
    assert!(targets.iter().all(|t| t["included_only"] == true && t["auto"] == false));
    let out = call(&w, &args, 0);
    assert_eq!(text(&out.stdout), "a1\n");
    let id = s.seen(|v| {
        let dispatch = &v.dispatches[0];
        let spec: serde_json::Value = serde_json::from_str(dispatch["inputs"]["spec"].as_str().unwrap()).unwrap();
        assert_eq!(spec["runs_on"], "tesser-2vcpu-no-snapshot");
        dispatch["inputs"]["run"].as_str().unwrap().to_owned()
    });
    let data: serde_json::Value = serde_json::from_slice(&call(&w, &["record", &id], 0).stdout).unwrap();
    assert_eq!(data["record"]["placement"]["candidates"]["batch"]["included_only"], true);
    call(&w, &["left", "other", "--timeout", "5m"], 2);
    call(&w, &["run", "-t", "other", "--paid", "always", "--timeout", "5m", "--", "true"], 125);
    assert_eq!(s.seen(|v| v.dispatches.len()), 1);
    no_branches(&s);
}

#[test]
fn provider_included_only_cannot_be_overridden_by_an_owned_cost_or_target_policy() {
    let (w, s) = app("app");
    let cfg = fs::read_to_string(&w.config).unwrap().replace(
        "[providers.builds.github_app]",
        "[providers.builds]\nincluded_only=true\n[providers.builds.github_app]",
    );
    for suffix in ["cost='own'", "included_only=false", "budget=5", "[targets.wrong]\nkind='local'\nprovider='builds'"]
    {
        fs::write(&w.config, format!("{cfg}\n{suffix}\n")).unwrap();
        call(&w, &["targets", "--json"], 125);
    }
    fs::write(&w.config, &cfg).unwrap();
    call(&w, &["run", "-t", "ci", "--", "true"], 125);
    assert_eq!(s.seen(|v| v.app_checks), 0);
}

#[test]
fn catalogue_project_app_routes_by_profile_and_enforces_the_reviewed_multiplier() {
    let (w, s) = app("app");
    let original = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, original.split("[providers.builds.github_app]").next().unwrap()).unwrap();
    call(
        &w,
        &[
            "connect",
            "tesser",
            "--name",
            "checks",
            "--set",
            "repo=o/r",
            "--set",
            "auth=github-app",
            "--set",
            "client_id=Iv1.fixture",
            "--set",
            "installation_id=42",
            "--set",
            "runs_on=tesser-4vcpu-no-snapshot",
            "--set",
            "minute_rate=2",
            "--set",
            "included_minutes=29",
        ],
        0,
    );
    let key = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/oci-test-key.pem");
    call(&w, &["reuse-connection", "checks", "extra", "--set", "runs_on=tesser-2vcpu-no-snapshot", "--apply"], 0);
    // The only fixture substitutions are the local API, Git endpoint and
    // signing-key source. The normal connection form cannot set these.
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace(
            "[providers.ci-checks.github_app]",
            &format!("[providers.ci-checks.github_app]\nkey_command=['/bin/cat','{}']", key.display()),
        )
        .replace(
            "[targets.extra]",
            &format!("[targets.extra]\napi_url='{}'\npush_url='{}'", s.url, s.runs_repo.display()),
        )
        .replace(
            "[targets.checks]",
            &format!("[targets.checks]\napi_url='{}'\npush_url='{}'", s.url, s.runs_repo.display()),
        );
    fs::write(&w.config, &cfg).unwrap();
    let args = [
        "run",
        "-t",
        "checks",
        "--paid",
        "always",
        "--timeout",
        "5m",
        "--need",
        "pool=tesser",
        "--need",
        "arch:x64",
        "--need",
        "vcpus=4",
        "--need",
        "cap:project_repository",
        "--",
        "cat a.txt",
    ];
    call(&w, &["left", "checks", "--timeout", "5m"], 2);
    call(&w, &args, 125);
    assert_eq!(s.seen(|v| v.app_checks), 0);
    fs::write(&w.config, cfg.replace("included_minutes = 29", "included_minutes = 30")).unwrap();
    call(&w, &["left", "checks", "--timeout", "5m"], 0);
    call(&w, &["left", "extra", "--timeout", "5m"], 0);
    assert_eq!(text(&call(&w, &args, 0).stdout), "a1\n");
    // The first dispatch drew from the very same allowance as this new target.
    call(&w, &["left", "extra", "--timeout", "5m"], 2);
    call(&w, &["run", "-t", "extra", "--paid", "always", "--timeout", "5m", "--", "true"], 125);
    s.seen(|v| {
        assert_eq!(v.dispatches.len(), 1);
        let spec: serde_json::Value =
            serde_json::from_str(v.dispatches[0]["inputs"]["spec"].as_str().unwrap()).unwrap();
        assert_eq!(spec["runs_on"], "tesser-4vcpu-no-snapshot");
    });
    no_branches(&s);
}
