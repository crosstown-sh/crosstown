mod common;

use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Command, Output, Stdio},
};

use common::{
    World,
    fake_circleci::{FakeCircleci, TOKEN},
    git, text,
};

const MTIMES: &str = r#"perl -e 'print join(" ", map { (stat)[9] } @ARGV), "\n"' a.txt c.txt; pwd"#;

/// A world with a circleci target `cci` pointed at a fake CircleCI.
fn world(mode: &'static str, extra: &str) -> (World, FakeCircleci) {
    let w = World::new("");
    let runs = w.root.join("runs.git");
    git(&w.root, &["init", "-q", "--bare", runs.to_str().unwrap()]);
    let fake = FakeCircleci::start(&runs, mode);
    let mut cfg = fs::read_to_string(&w.config).unwrap();
    cfg.push_str(&format!(
        "\n[targets.cci]\nkind = \"circleci\"\nproject = \"circleci/org/proj\"\ndefinition_id = \"def-1\"\nrepo = \"o/r\"\n\
         api_url = \"{}\"\ngithub_api_url = \"{}\"\npush_url = \"{}\"\nresource_class = \"arm.large\"\nauto = false\n{extra}\n",
        fake.url,
        fake.url,
        runs.display()
    ));
    fs::write(&w.config, cfg).unwrap();
    (w, fake)
}

fn cci(w: &World, args: &[&str]) -> Command {
    let mut all = vec!["run", "-t", "cci"];
    all.extend_from_slice(args);
    let mut cmd = w.xt(&all);
    cmd.env("CIRCLECI_TOKEN", TOKEN).env("GITHUB_TOKEN", "push-token").env("XT_POLL_MS", "100");
    cmd
}

fn out(mut cmd: Command) -> Output {
    cmd.output().unwrap()
}

#[test]
fn selected_files_include_only_the_generated_ci_configuration_and_requested_data() {
    let (w, fake) = world("ok", "");
    fs::create_dir_all(w.repo.join(".circleci")).unwrap();
    fs::write(w.repo.join(".circleci/config.yml"), "private").unwrap();
    let o = out(cci(&w, &["--files", "a.txt", "--dirty", "--", "test ! -e c.txt && cat a.txt"]));
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "a1\n");
    assert_eq!(fake.seen(|s| s.triggers.len()), 1);
    let files = git(&w.root.join("runs.git"), &["ls-tree", "-r", "--name-only", "refs/heads/xt/base/files-app"]);
    assert_eq!(files.lines().count(), 2, "{files}");
    assert!(files.contains(".circleci/") && files.ends_with("a.txt"), "{files}");
}

#[test]
fn runs_committed_work_and_exits_with_the_commands_code() {
    let (w, fake) = world("ok", "");
    let o = out(cci(&w, &["--", "cat a.txt; echo to-stderr >&2; exit 5"]));
    assert_eq!(o.status.code(), Some(5), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "a1\nto-stderr\n");
    let body = fake.seen(|s| s.triggers[0].clone());
    assert_eq!(body["definition_id"], "def-1");
    assert_eq!(body["config"]["branch"], body["checkout"]["branch"], "CircleCI wants one ref for both");
    assert!(body["checkout"]["branch"].as_str().unwrap().starts_with("xt/"));
    assert_eq!(body["parameters"]["resource_class"], "arm.large");
    assert_eq!(body["parameters"]["machine"], false);
    let refs = git(&w.root.join("runs.git"), &["for-each-ref", "--format=%(refname)"]);
    assert_eq!(refs, "refs/heads/xt/base/app", "the scratch branch is gone");
}

#[test]
fn a_command_with_quotes_and_newlines_survives_the_trip() {
    let (w, _fake) = world("ok", "");
    let o = out(cci(&w, &["--", "printf '%s\\n' \"it's\" '$HOME' \"a\nb\""]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "it's\n$HOME\na\nb\n");
}

#[test]
fn a_long_command_goes_in_several_parameters() {
    let (w, _fake) = world("ok", "");
    let long = format!("echo {}", "x".repeat(3000));
    let o = out(cci(&w, &["--", &long]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout).trim().len(), 3000);
}

#[test]
fn fetches_files_back_from_the_artifacts() {
    let (w, _fake) = world("ok", "");
    let dest = w.root.join("got");
    let o = out(cci(
        &w,
        &["--fetch", "out/*.xml", "--out", dest.to_str().unwrap(), "--", "mkdir -p out && echo '<r/>' > out/junit.xml"],
    ));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(fs::read_to_string(dest.join("out/junit.xml")).unwrap(), "<r/>\n");
}

#[test]
fn setup_can_pass_variables_on() {
    let (w, _fake) = world("ok", "setup = \"echo FROM_SETUP=yes >> $XT_ENV\"\n");
    let o = out(cci(&w, &["--", "echo $FROM_SETUP"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "yes\n");
}

#[test]
fn a_signal_cancels_the_workflow() {
    let (w, fake) = world("ok", "");
    let mut child = cci(&w, &["--", "sleep 30"]).stderr(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    for line in lines.by_ref() {
        if line.unwrap().contains("xt: running") {
            break;
        }
    }
    Command::new("kill").arg("-TERM").arg(child.id().to_string()).status().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert_eq!(fake.seen(|s| s.cancels.len()), 1);
}

#[test]
fn with_a_cache_unchanged_files_keep_their_times_between_runs() {
    let (w, _fake) = world("ok", "cache = \"restore\"\n");
    let first = out(cci(&w, &["--", MTIMES]));
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    let t = |o: &Output| -> (u64, u64, String) {
        let s = text(&o.stdout);
        let mut l = s.lines();
        let mut n = l.next().unwrap().split_whitespace().map(|x| x.parse::<u64>().unwrap());
        (n.next().unwrap(), n.next().unwrap(), l.next().unwrap().to_string())
    };
    let (a1, c1, dir) = t(&first);
    assert!(dir.ends_with("xt-cache/src"), "{dir}");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(w.repo.join("a.txt"), "a2\n").unwrap();
    git(&w.repo, &["commit", "-qam", "two"]);
    let (a2, c2, _) = t(&out(cci(&w, &["--", MTIMES])));
    assert_eq!(c2, c1);
    assert!(a2 > a1);
}

#[test]
fn a_config_error_is_an_answer() {
    let (w, _fake) = world("errored", "");
    let o = out(cci(&w, &["--", "true"]));
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("couldn't start the pipeline: Unknown parameter"), "{}", text(&o.stderr));
}

#[test]
fn without_its_tokens_circleci_isnt_eligible() {
    let (w, _fake) = world("ok", "");
    let o = w.xt(&["run", "-t", "cci", "--", "true"]).env_remove("CIRCLECI_TOKEN").output().unwrap();
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("needs CIRCLECI_TOKEN"), "{}", text(&o.stderr));
}

#[test]
fn the_token_never_reaches_artifact_storage() {
    let (w, fake) = world("storage", "");
    let dest = w.root.join("got");
    let o = out(cci(
        &w,
        &["--fetch", "out/r.txt", "--out", dest.to_str().unwrap(), "--", "mkdir -p out && echo r > out/r.txt; exit 3"],
    ));
    assert_eq!(o.status.code(), Some(3), "{}", text(&o.stderr));
    assert_eq!(fs::read_to_string(dest.join("out/r.txt")).unwrap(), "r\n");
    assert!(fake.seen(|s| s.storage_hits) >= 3, "the log, the exit code and the file came from storage");
    assert_eq!(fake.seen(|s| s.storage_with_token), 0, "none of them carried the token");
}

/// The run's record, from the only run in the world's state.
fn only_run(w: &World) -> serde_json::Value {
    let runs: Vec<_> = fs::read_dir(w.state.join("runs")).unwrap().flatten().collect();
    assert_eq!(runs.len(), 1);
    serde_json::from_slice(&fs::read(runs[0].path().join("meta.json")).unwrap()).unwrap()
}

#[test]
fn the_artifact_host_gets_the_token_and_storage_still_doesnt() {
    let (w, fake) = world("artifact-host", "");
    // The cci table is the config's last, so this line is the target's.
    let mut cfg = fs::read_to_string(&w.config).unwrap();
    cfg.push_str(&format!("artifacts_url = \"{}\"\n", fake.artifacts_url));
    fs::write(&w.config, cfg).unwrap();
    let dest = w.root.join("got");
    let o = out(cci(
        &w,
        &[
            "--fetch",
            "out/r.txt",
            "--out",
            dest.to_str().unwrap(),
            "--",
            "mkdir -p out && echo r > out/r.txt; echo ran; exit 3",
        ],
    ));
    assert_eq!(o.status.code(), Some(3), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "ran\n", "the log came back");
    assert_eq!(fs::read_to_string(dest.join("out/r.txt")).unwrap(), "r\n");
    let (hits, with_token) = fake.seen(|s| (s.artifact_hits, s.artifact_with_token));
    assert!(
        hits >= 3 && with_token == hits,
        "the log, exit code and file each asked with the token: {with_token}/{hits}"
    );
    assert!(fake.seen(|s| s.storage_hits) >= 1, "the file came from storage");
    assert_eq!(fake.seen(|s| s.storage_with_token), 0, "storage never got the token");
    assert_eq!(only_run(&w)["state"], "done");
}

#[test]
fn a_run_whose_artifacts_cant_be_fetched_is_unreachable_not_failed() {
    // The artifact host isn't the target's (that's output.circle-artifacts.com by default),
    // so it gets no token and answers 404, as CircleCI's did to xt from 19 December 2026.
    let (w, fake) = world("artifact-host", "");
    let o = out(cci(&w, &["--", "echo ran"]));
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(125), "{err}");
    assert!(err.contains("results unreachable"), "{err}");
    assert!(err.contains("answered 404"), "{err}");
    assert!(!err.contains(" failed") && !err.contains("unconfirmed"), "{err}");
    assert!(!err.contains(TOKEN) && !text(&o.stdout).contains(TOKEN), "the token is never printed");
    assert!(fake.seen(|s| s.artifact_hits) >= 1);
    assert_eq!(fake.seen(|s| s.artifact_with_token), 0, "the token went only to a trusted origin");
    let run = only_run(&w);
    assert_eq!(run["state"], "unreachable");
    assert_eq!(run["exit"], serde_json::Value::Null);
}

#[test]
fn a_fetched_path_cant_leave_the_output_directory() {
    let (w, _fake) = world("evil-paths", "");
    let dest = w.root.join("got");
    let o = out(cci(
        &w,
        &["--fetch", "out/r.txt", "--out", dest.to_str().unwrap(), "--", "mkdir -p out && echo r > out/r.txt"],
    ));
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("not a plain relative path"), "{}", text(&o.stderr));
    assert!(!w.root.join("escape.txt").exists() && !w.root.parent().unwrap().join("escape.txt").exists());
}

#[test]
fn artifacts_on_later_pages_are_read() {
    let (w, _fake) = world("paged", "");
    let dest = w.root.join("got");
    let o = out(cci(
        &w,
        &[
            "--fetch",
            "out/*",
            "--out",
            dest.to_str().unwrap(),
            "--",
            "mkdir -p out && echo a > out/a && echo b > out/b; exit 6",
        ],
    ));
    assert_eq!(o.status.code(), Some(6), "{}", text(&o.stderr));
    assert!(dest.join("out/a").exists() && dest.join("out/b").exists());
}

#[test]
fn a_public_runs_repository_gets_nothing() {
    let (w, fake) = world("ok", "");
    let cfg = fs::read_to_string(&w.config).unwrap().replace("repo = \"o/r\"", "repo = \"o/public\"");
    fs::write(&w.config, cfg).unwrap();
    let o = out(cci(&w, &["--", "true"]));
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("o/public isn't private"), "{}", text(&o.stderr));
    assert_eq!(fake.seen(|s| s.triggers.len()), 0);
}

#[test]
fn a_stop_before_the_workflow_exists_still_cancels_it() {
    let (w, fake) = world("slow-workflow", "");
    let mut child = cci(&w, &["--", "sleep 30"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while fake.seen(|s| s.triggers.is_empty()) && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Command::new("kill").arg("-TERM").arg(child.id().to_string()).status().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert_eq!(fake.seen(|s| s.cancels.len()), 1, "the workflow that appeared later was cancelled");
}

#[test]
fn a_run_goes_though_the_workspace_base_cant_be_moved() {
    let (w, _fake) = world("ok", "");
    // As when another run from this workspace is moving it at the same moment.
    let hook = w.root.join("runs.git/hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nif grep -q ' refs/heads/xt/base/'; then echo 'cannot lock ref' >&2; exit 1; fi\n")
        .unwrap();
    Command::new("chmod").arg("755").arg(&hook).status().unwrap();
    let o = out(cci(&w, &["--", "echo went"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "went\n");
}

#[test]
fn the_step_stops_setup_and_command_at_the_runs_limit() {
    // CircleCI's job bounds its own minutes, whatever becomes of the xt that started it.
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join("src")).unwrap();
    let spec = "XT_SPEC_COMMAND='sleep 30 & sleep 30; echo late'\nXT_SPEC_DIR=''\nXT_SPEC_SETUP=''\nXT_SPEC_ENV=''\n\
                XT_SPEC_FETCH=''\nXT_SPEC_CACHE=none\nXT_SPEC_LIMIT=1\n";
    let mut enc = Command::new("base64").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut enc.stdin.take().unwrap(), spec.as_bytes()).unwrap();
    let b64 = text(&enc.wait_with_output().unwrap().stdout).split_whitespace().collect::<String>();
    let started = std::time::Instant::now();
    let o = Command::new("bash")
        .arg("-c")
        .arg(include_str!("../src/kind/circleci-step.sh"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("XT_SPEC_00", b64)
        .current_dir(home.path().join("src"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(started.elapsed().as_secs() < 15, "stopped at its limit, not after the command's 30 s");
    let art = home.path().join("xt-art");
    assert_eq!(fs::read_to_string(art.join("exit-code")).unwrap().trim(), "124");
    let log = fs::read_to_string(art.join("log.txt")).unwrap();
    assert!(log.contains("xt: the run reached its limit of 1 s"), "{log}");
    assert!(!log.contains("late"), "{log}");
}

#[test]
fn the_step_may_be_quiet_until_the_jobs_limit_and_a_run_that_cant_fit_is_refused() {
    let (w, fake) = world("ok", "");
    // CircleCI's Free plan stops a job after an hour: with no timeout, that's the limit.
    let o = out(cci(&w, &["--", "true"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let o = out(cci(&w, &["--timeout", "20m", "--", "true"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let sent: Vec<String> =
        fake.seen(|s| s.triggers.iter().map(|t| t["parameters"]["no_output"].as_str().unwrap().to_string()).collect());
    assert_eq!(sent, ["60m", "30m"]);
    let c = text(&w.xt(&["setup", "circleci"]).output().unwrap().stdout);
    assert!(c.contains("          no_output_timeout: << pipeline.parameters.no_output >>"), "{c}");
    // A timeout CircleCI would cut short is refused before anything starts.
    let o = out(cci(&w, &["--timeout", "2h", "--", "true"]));
    assert_eq!(o.status.code(), Some(125));
    assert!(
        text(&o.stderr)
            .contains("stops a job after 60 min (max_job_minutes), so a run's timeout there is at most 50m00s"),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(fake.seen(|s| s.triggers.len()), 2, "a refused run starts no pipeline");
    let o = w.xt(&["left", "cci", "--timeout", "2h"]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o.stdout).contains("cci: stops a job after 60 min"), "{}", text(&o.stdout));
}

#[test]
fn a_plan_with_longer_jobs_says_so_in_max_job_minutes() {
    let (w, fake) = world("ok", "max_job_minutes = 180\n");
    let o = out(cci(&w, &["--timeout", "2h", "--", "true"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(fake.seen(|s| s.triggers[0]["parameters"]["no_output"].clone()), "130m");
}

#[test]
fn lost_reply_holds_minutes_until_the_exact_snapshot_and_ended_job_are_found() {
    let (w, fake) = world("lost", "included_minutes = 40\nminute_rate = 2\nslots = 2\n");
    let lost = out(cci(&w, &["--timeout", "5m", "--", "echo once"]));
    assert_eq!(lost.status.code(), Some(125));
    let id = fake.seen(|s| s.triggers[0]["parameters"]["run"].as_str().unwrap().to_owned());
    let cancel =
        || w.xt(&["cancel", &id]).env("CIRCLECI_TOKEN", TOKEN).env("GITHUB_TOKEN", "push-token").output().unwrap();
    let usage = || text(&w.run(&["usage"]).stdout);
    assert!(text(&lost.stderr).contains("unconfirmed CI charge"), "{}", text(&lost.stderr));
    // Another slot is free, but another 30-minute reservation would overspend.
    let left = || w.run(&["left", "cci", "--timeout", "5m"]);
    assert_eq!(left().status.code(), Some(1));
    assert!(usage().contains("30 held back"), "{}", usage());
    let wrong = cancel();
    assert_eq!(wrong.status.code(), Some(125));
    assert!(text(&wrong.stderr).contains("unique pipeline"), "{}", text(&wrong.stderr));
    fake.reveal_snapshot();
    let early = cancel();
    assert_eq!(early.status.code(), Some(125), "a pipeline with no visible workflow is unresolved");
    assert_eq!(left().status.code(), Some(1));
    let confirmed = cancel();
    assert!(confirmed.status.success(), "{}", text(&confirmed.stderr));
    assert_eq!(left().status.code(), Some(0));
    assert!(usage().contains("circleci: 1 runs, 6 minutes counted, 34 of 40 included left"), "{}", usage());
    assert_eq!(fake.seen(|s| (s.triggers.len(), s.cancels.len())), (1, 0));
}

#[test]
fn a_pipeline_rejected_before_a_job_costs_nothing() {
    let (w, _fake) = world("errored", "included_minutes = 30\nslots = 1\n");
    let rejected = out(cci(&w, &["--timeout", "5m", "--", "true"]));
    assert_eq!(rejected.status.code(), Some(125));
    assert_eq!(w.run(&["left", "cci", "--timeout", "5m"]).status.code(), Some(0));
    let usage = text(&w.run(&["usage"]).stdout);
    assert!(usage.contains("circleci: 1 runs, 0 minutes counted, 30 of 30 included left"), "{usage}");
}

#[test]
fn connector_contract() {
    let (w, _fake) = world("ok", "");
    common::conformance::check(&w, "cci", "container", "third_party", |args| cci(&w, args));
}

#[test]
fn job_returns_summary_and_only_requested_artifacts() {
    let (w, _fake) = world("ok", "");
    let receipt = common::conformance::result_bundle(&w, "cci", "provider", |args| cci(&w, args));
    assert!(receipt["circleci_pipeline"].is_string());
}
