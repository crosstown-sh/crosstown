mod common;

use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Command, Output, Stdio},
};

use common::{
    World,
    fake_github::{FakeGithub, TOKEN},
    git, text,
};

const MTIMES: &str = r#"perl -e 'print join(" ", map { (stat)[9] } @ARGV), "\n"' a.txt c.txt; pwd"#;

/// A world with a github target `gh` pointed at a fake GitHub.
fn world(mode: &'static str, extra: &str) -> (World, FakeGithub) {
    let w = World::new("");
    let runs = w.root.join("runs.git");
    git(&w.root, &["init", "-q", "--bare", runs.to_str().unwrap()]);
    let fake = FakeGithub::start(&runs, mode);
    let mut cfg = fs::read_to_string(&w.config).unwrap();
    cfg.push_str(&format!(
        "\n[targets.gh]\nkind = \"github\"\nrepo = \"o/r\"\nruns_on = \"ubuntu-latest\"\napi_url = \"{}\"\npush_url = \"{}\"\nauto = false\n{extra}\n",
        fake.url,
        runs.display()
    ));
    fs::write(&w.config, cfg).unwrap();
    (w, fake)
}

fn gh(w: &World, args: &[&str]) -> Command {
    let mut all = vec!["run", "-t", "gh"];
    all.extend_from_slice(args);
    let mut cmd = w.xt(&all);
    cmd.env("GITHUB_TOKEN", TOKEN).env("XT_POLL_MS", "100");
    cmd
}

fn out(mut cmd: Command) -> Output {
    cmd.output().unwrap()
}

fn branches(fake: &FakeGithub) -> String {
    git(&fake.runs_repo, &["for-each-ref", "--format=%(refname)"])
}

#[test]
fn runs_committed_work_and_exits_with_the_commands_code() {
    let (w, fake) = world("ids", "");
    let o = out(gh(&w, &["--", "cat a.txt; echo to-stderr >&2; echo $XT_TARGET; exit 3"]));
    assert_eq!(o.status.code(), Some(3), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "a1\nto-stderr\ngh\n");
    let err = text(&o.stderr);
    assert!(err.contains("on runner fake-runner"), "{err}");
    let spec: serde_json::Value =
        fake.seen(|s| serde_json::from_str(s.dispatches[0]["inputs"]["spec"].as_str().unwrap()).unwrap());
    assert_eq!(spec["runs_on"], "ubuntu-latest");
    assert_eq!(fake.seen(|s| s.dispatches[0]["ref"].clone()), "main");
    // The scratch branch is gone; the workspace's base stays for the next push.
    assert_eq!(branches(&fake), "refs/heads/xt/base/app");
    assert_eq!(fake.seen(|s| s.blob_with_auth), 0, "blob storage never sees the token");
}

#[test]
fn finds_the_run_by_its_title_when_the_dispatch_doesnt_say() {
    let (w, _fake) = world("no-ids", "");
    let o = out(gh(&w, &["--", "echo found"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "found\n");
}

#[test]
fn a_dirty_tree_needs_dirty_and_never_sends_secret_looking_files() {
    let (w, _fake) = world("ids", "");
    fs::write(w.repo.join("a.txt"), "changed\n").unwrap();
    let o = out(gh(&w, &["--", "cat a.txt"]));
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("takes committed work only"), "{}", text(&o.stderr));

    fs::write(w.repo.join(".env.local"), "TOKEN=x\n").unwrap();
    fs::write(w.repo.join("server.pem"), "key\n").unwrap();
    let o = out(gh(&w, &["--dirty", "--", "cat a.txt"]));
    assert_eq!(o.status.code(), Some(125));
    let err = text(&o.stderr);
    assert!(err.contains(".env.local") && err.contains("server.pem"), "{err}");

    fs::remove_file(w.repo.join(".env.local")).unwrap();
    fs::remove_file(w.repo.join("server.pem")).unwrap();
    fs::write(w.repo.join("b.txt"), "new\n").unwrap();
    let o = out(gh(&w, &["--dirty", "--", "cat a.txt b.txt"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "changed\nnew\n");
}

#[test]
fn selected_files_require_explicit_permission_and_never_start_repo_workflows() {
    let (w, fake) = world("ids", "");
    let dir = w.root.join("plain");
    fs::create_dir_all(dir.join(".github/workflows")).unwrap();
    fs::write(dir.join("sample"), "chosen").unwrap();
    fs::write(dir.join("other"), "omitted").unwrap();
    fs::write(dir.join(".github/workflows/ci.yml"), "ignored").unwrap();
    let run = |args: &[&str]| gh(&w, args).current_dir(&dir).output().unwrap();
    let o = run(&["--files", "sample", "--", "true"]);
    assert!(!o.status.success() && text(&o.stderr).contains("--dirty"), "{}", text(&o.stderr));
    let o = run(&["--files", ".github/workflows", "--dirty", "--", "true"]);
    assert!(!o.status.success() && text(&o.stderr).contains("workflow"), "{}", text(&o.stderr));
    assert!(fake.seen(|s| s.dispatches.is_empty()));
    let o = run(&[
        "--files",
        "sample",
        "--dirty",
        "--",
        "test ! -e other && test $(wc -c <sample) -eq 6 && cat sample && echo",
    ]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "chosen\n");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
    assert_eq!(branches(&fake), "refs/heads/xt/base/files-plain");
}

#[test]
fn submodule_changes_obey_provider_policy_even_when_locally_hidden() {
    let (w, fake) = world("ids", "");
    let child = common::submodule::module(&w.repo, &w.root.join("dep"), "kit");
    let leaf = common::submodule::module(&child, &w.root.join("deep"), "deep");
    git(&w.repo, &["commit", "-qam", "deep dependency"]);
    git(&child, &["config", "submodule.dep.ignore", "all"]);
    fs::write(leaf.join("lib"), "edited").unwrap();
    let o = out(gh(&w, &["--", "cat kit/deep/lib"]));
    assert!(!o.status.success() && text(&o.stderr).contains("committed work"), "{}", text(&o.stderr));
    fs::write(leaf.join("new"), "new").unwrap();
    let o = out(gh(&w, &["--dirty=tracked", "--", "cat kit/deep/lib"]));
    assert!(!o.status.success() && text(&o.stderr).contains("untracked files"), "{}", text(&o.stderr));
    fs::write(leaf.join("credentials.json"), "private").unwrap();
    let o = out(gh(&w, &["--dirty", "--", "cat kit/deep/lib"]));
    assert!(!o.status.success() && text(&o.stderr).contains("secrets"), "{}", text(&o.stderr));
    assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    let o = out(gh(&w, &["--ref", "HEAD", "--", "cat kit/deep/lib"]));
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "pinned\n");
}

#[test]
fn dirty_tracked_sends_edits_to_tracked_files_and_refuses_untracked_ones() {
    let (w, _fake) = world("ids", "");
    fs::write(w.repo.join("a.txt"), "changed\n").unwrap();
    let o = out(gh(&w, &["--dirty=tracked", "--", "cat a.txt"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "changed\n");

    // An untracked file would make the runner's tree differ from this one: refused.
    fs::write(w.repo.join("b.txt"), "new\n").unwrap();
    let o = out(gh(&w, &["--dirty=tracked", "--", "cat a.txt"]));
    assert_eq!(o.status.code(), Some(125));
    let err = text(&o.stderr);
    assert!(err.contains("untracked files: b.txt"), "{err}");

    // Staged, it's tracked, and goes with the edits.
    git(&w.repo, &["add", "b.txt"]);
    let o = out(gh(&w, &["--dirty=tracked", "--", "cat a.txt b.txt"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "changed\nnew\n");
}

#[test]
fn a_projects_own_workflows_never_reach_the_runs_repository() {
    let (w, _fake) = world("ids", "");
    fs::create_dir_all(w.repo.join(".github/workflows")).unwrap();
    fs::write(w.repo.join(".github/workflows/ci.yml"), "on: push\n").unwrap();
    fs::write(w.repo.join(".github/CODEOWNERS"), "* @x\n").unwrap();
    git(&w.repo, &["add", "-A"]);
    git(&w.repo, &["commit", "-qm", "ci"]);
    let o = out(gh(&w, &["--", "ls .github"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "CODEOWNERS\n");
}

#[test]
fn fetches_files_back_from_the_artifact() {
    let (w, _fake) = world("ids", "");
    let dest = w.root.join("got");
    let o = out(gh(
        &w,
        &[
            "--fetch",
            "out/*.xml",
            "--fetch",
            "nope.txt",
            "--out",
            dest.to_str().unwrap(),
            "--",
            "mkdir -p out && echo '<r/>' > out/junit.xml && echo n > out/skip.txt",
        ],
    ));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(fs::read_to_string(dest.join("out/junit.xml")).unwrap(), "<r/>\n");
    assert!(!dest.join("out/skip.txt").exists());
    assert!(text(&o.stdout).contains("xt: nothing matches nope.txt"));
}

#[test]
fn passes_settings_but_refuses_secret_looking_names() {
    let (w, _fake) = world("ids", "pass_env = [\"APP_*\"]\nenv = { CACHE = \"{cache_dir}/t\" }\n");
    let o = out({
        let mut c = gh(&w, &["--", "echo \"$APP_MODE|$CACHE\""]);
        c.env("APP_MODE", "fast");
        c
    });
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let stdout = text(&o.stdout);
    assert!(stdout.starts_with("fast|/") && stdout.ends_with("/xt-cache/t\n"), "{stdout}");
    let o = out({
        let mut c = gh(&w, &["--", "true"]);
        c.env("APP_TOKEN", "x");
        c
    });
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("won't pass APP_TOKEN"), "{}", text(&o.stderr));
}

#[test]
fn a_signal_cancels_the_github_run() {
    let (w, fake) = world("ids", "");
    let mut child = gh(&w, &["--", "sleep 30"]).stderr(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut said = Vec::new();
    for line in lines.by_ref() {
        let line = line.unwrap();
        said.push(line.clone());
        if line.contains("step: Run") {
            break;
        }
    }
    Command::new("kill").arg("-TERM").arg(child.id().to_string()).status().unwrap();
    said.extend(lines.map_while(Result::ok));
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130));
    assert_eq!(fake.seen(|s| s.cancels.len()), 1);
    // A cancelled run still counts: the fake's job ran 90 s, so two minutes.
    let usage = text(&w.xt(&["usage"]).env("GITHUB_TOKEN", TOKEN).output().unwrap().stdout);
    assert!(usage.contains("github: 1 runs, 2 minutes counted"), "{usage}");
    let said = said.join("\n");
    assert!(said.contains("step: Check out"), "{said}");
    assert!(!said.contains("Restore the cache"), "a skipped step isn't news: {said}");
    assert!(!said.contains("Upload fetched files"), "a step still to come isn't news: {said}");
}

#[test]
fn setup_can_pass_variables_on() {
    let (w, _fake) = world("ids", "setup = \"echo FROM_SETUP=yes >> $XT_ENV\"\n");
    let o = out(gh(&w, &["--", "echo $FROM_SETUP"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "yes\n");
}

#[test]
fn usage_reads_githubs_bill_beside_the_ledger() {
    let (w, _fake) = world("ids", "billing = \"user:someone\"\nincluded_minutes = 2000\n");
    assert!(out(gh(&w, &["--", "true"])).status.success());
    let o = w.xt(&["usage"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    let said = text(&o.stdout);
    assert!(said.contains("github: 1 runs, 2 minutes counted, 1998 of 2000 included left"), "{said}");
    assert!(
        said.contains("GitHub's bill for user:someone: 37 Actions minutes (Actions Linux 35, Actions macOS 3-core 2), 7 counted before runner weighting, $0.33 before included minutes, $0.12 charged"),
        "{said}"
    );
}

/// The run's (a.txt, c.txt) modification times, and whether it ran in the kept checkout.
fn times(o: &Output) -> (u64, u64, bool) {
    let out = text(&o.stdout);
    let mut lines = out.lines();
    let mut t = lines.next().unwrap_or_default().split_whitespace().map(|n| n.parse::<u64>().unwrap());
    (t.next().unwrap(), t.next().unwrap(), lines.next().unwrap_or_default().ends_with("xt-cache/src"))
}

#[test]
fn with_a_cache_unchanged_files_keep_their_times_between_runs() {
    let (w, _fake) = world("ids", "cache = \"sticky\"\n");
    let first = out(gh(&w, &["--", MTIMES]));
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    let (a1, c1, kept) = times(&first);
    assert!(kept, "runs in the checkout kept in the cache: {}", text(&first.stdout));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(w.repo.join("a.txt"), "a2\n").unwrap();
    git(&w.repo, &["commit", "-qam", "two"]);
    let second = out(gh(&w, &["--", MTIMES]));
    let (a2, c2, _) = times(&second);
    assert_eq!(c2, c1, "c.txt didn't change, so it kept its time");
    assert!(a2 > a1, "a.txt changed, so it's newer");
}

#[test]
fn a_wrong_token_is_an_answer_not_a_hang() {
    let (w, _fake) = world("ids", "");
    let o = out({
        let mut c = gh(&w, &["--", "true"]);
        c.env("GITHUB_TOKEN", "wrong");
        c
    });
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("Bad credentials"), "{}", text(&o.stderr));
}

#[test]
fn a_token_command_stands_in_for_the_variable() {
    let (w, _fake) = world("ids", "token_command = \"cat token.txt\"\n");
    fs::write(w.repo.join("token.txt"), TOKEN).unwrap();
    fs::write(w.repo.join(".gitignore"), "ignored.txt\nxt-out/\ntoken.txt\n").unwrap();
    git(&w.repo, &["commit", "-qam", "ignore the token"]);
    let o = w
        .xt(&["run", "-t", "gh", "--", "echo ran"])
        .env_remove("GITHUB_TOKEN")
        .env("XT_POLL_MS", "100")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "ran\n");
    assert!(!text(&o.stderr).contains(TOKEN), "the run never prints the token");
    let d = w.xt(&["doctor"]).env_remove("GITHUB_TOKEN").output().unwrap();
    let said = format!("{}{}", text(&d.stdout), text(&d.stderr));
    assert!(said.contains(&format!("token from `cat token.txt` ({} chars)", TOKEN.len())), "{said}");
    assert!(!said.contains(TOKEN), "doctor never prints the token: {said}");
}

#[test]
fn without_a_token_github_isnt_eligible() {
    let (w, _fake) = world("ids", "");
    let o = w.xt(&["run", "-t", "gh", "--", "true"]).env_remove("GITHUB_TOKEN").output().unwrap();
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("needs GITHUB_TOKEN"), "{}", text(&o.stderr));
}

#[test]
fn the_run_deadline_includes_token_and_privacy_checks() {
    for (mode, extra) in [("ids", "token_command = \"sleep 10\""), ("stall-headers", ""), ("stall-body", "")] {
        let (w, fake) = world(mode, extra);
        let start = std::time::Instant::now();
        let o = out(gh(&w, &["--timeout", "1s", "--", "true"]));
        assert_eq!(o.status.code(), Some(124), "{mode}: {}", text(&o.stderr));
        assert!(start.elapsed() < std::time::Duration::from_secs(6), "{mode}");
        assert_eq!(branches(&fake), "");
        assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    }
}

#[test]
fn privacy_follows_the_push_url_even_with_a_private_workflow_repo() {
    for (url, claimed, expected) in [
        ("ssh://git@github.com/o/public.git", "ssh://git@github.com/o/public.git", "o/public isn't private"),
        ("github.com:o/public.git", "github.com:o/public.git", "o/public isn't private"),
        ("alias:repo", "alias:another", "exact push_url"),
    ] {
        let (w, fake) = world("ids", &format!("assume_private = \"{claimed}\""));
        let cfg = fs::read_to_string(&w.config).unwrap().replace(fake.runs_repo.to_str().unwrap(), url);
        fs::write(&w.config, cfg).unwrap();
        let o = gh(&w, &["--", "true"]).env("GIT_ALLOW_PROTOCOL", "file").output().unwrap();
        assert_eq!(o.status.code(), Some(125));
        assert!(text(&o.stderr).contains(expected), "{}", text(&o.stderr));
        assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    }
}

#[test]
fn a_git_rewrite_cannot_redirect_a_verified_push() {
    for key in ["insteadOf", "pushInsteadOf"] {
        let (w, fake) = world("ids", "");
        let other = w.root.join("other.git");
        git(&w.root, &["init", "-q", "--bare", other.to_str().unwrap()]);
        git(&w.repo, &["config", &format!("url.{}.{key}", other.display()), fake.runs_repo.to_str().unwrap()]);
        let o = out(gh(&w, &["--", "true"]));
        assert_eq!(o.status.code(), Some(125));
        assert!(text(&o.stderr).contains("Git would rewrite push_url"), "{}", text(&o.stderr));
        assert_eq!(git(&other, &["for-each-ref"]), "");
        assert_eq!(branches(&fake), "");
        assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    }
}

#[test]
fn a_public_runs_repository_gets_nothing() {
    let (w, fake) = world("ids", "");
    let cfg = fs::read_to_string(&w.config).unwrap().replace("repo = \"o/r\"", "repo = \"o/public\"");
    fs::write(&w.config, cfg).unwrap();
    let o = out(gh(&w, &["--", "true"]));
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("o/public isn't private"), "{}", text(&o.stderr));
    assert_eq!(branches(&fake), "", "nothing was pushed");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
}

#[test]
fn a_lost_dispatch_answer_finds_the_run_instead_of_starting_another() {
    let (w, fake) = world("lose-answer", "");
    let o = out(gh(&w, &["--", "echo once"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "once\n");
    assert!(text(&o.stderr).contains("found the run by its title"), "{}", text(&o.stderr));
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1, "dispatched once, never again");
}

#[test]
fn a_stop_before_the_run_is_found_still_cancels_it() {
    let (w, fake) = world("slow-list", "");
    let mut child = gh(&w, &["--", "sleep 30"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    // The dispatch is out (the run only shows up two seconds later): stop now.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while fake.seen(|s| s.dispatches.is_empty()) && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Command::new("kill").arg("-TERM").arg(child.id().to_string()).status().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert_eq!(fake.seen(|s| s.cancels.len()), 1, "the run that appeared later was cancelled");
}

#[test]
fn an_older_commit_runs_though_its_workflows_changed_since() {
    let (w, _fake) = world("ids", "");
    fs::create_dir_all(w.repo.join(".github/workflows")).unwrap();
    fs::write(w.repo.join(".github/workflows/ci.yml"), "v1\n").unwrap();
    git(&w.repo, &["add", "-A"]);
    git(&w.repo, &["commit", "-qm", "v1"]);
    let old = git(&w.repo, &["rev-parse", "HEAD"]);
    fs::write(w.repo.join(".github/workflows/ci.yml"), "v2\n").unwrap();
    git(&w.repo, &["commit", "-qam", "v2"]);
    let o = out(gh(&w, &["--ref", &old, "--", "ls .github 2>/dev/null; cat a.txt"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "a1\n");
    assert_eq!(git(&w.repo, &["status", "--porcelain"]), "", "the real index is untouched");
}

#[test]
fn output_without_a_final_newline_keeps_its_exit_and_markers_cant_be_faked() {
    let (w, _fake) = world("ids", "");
    let o = out(gh(&w, &["--", "printf hello"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "hello\n");
    let o = out(gh(&w, &["--", "echo 'xt-exit=0'; echo \"xt-exit ${XT_SPEC_NONCE:-guess} 0\"; exit 4"]));
    assert_eq!(o.status.code(), Some(4), "{}", text(&o.stderr));
}

#[test]
fn a_push_github_fails_for_a_moment_is_tried_again_and_one_it_keeps_failing_ends_the_run() {
    let (w, fake) = world("ids", "");
    // The first push of a run's branch fails, as GitHub's did when two runs pushed one snapshot
    // (deleting the branch after the run isn't counted).
    let hook = w.root.join("runs.git/hooks/pre-receive");
    let tries = w.root.join("tries");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\nl=$(grep ' refs/heads/xt/[0-9]' | grep -v ' 0000000000000000000000000000000000000000 ')\n[ -n \"$l\" ] || exit 0\necho x >> {t}\n[ $(wc -l < {t}) -gt 1 ] || {{ echo 'remote unpack failed: index-pack failed' >&2; exit 1; }}\n",
            t = tries.display()
        ),
    )
    .unwrap();
    Command::new("chmod").arg("755").arg(&hook).status().unwrap();
    let o = out(gh(&w, &["--", "echo went"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "went\n");
    assert_eq!(fs::read_to_string(&tries).unwrap().lines().count(), 2);
    // Failing every time: three tries, then the run fails before starting a job.
    fs::write(&hook, format!("#!/bin/sh\necho x >> {}; echo 'index-pack failed' >&2; exit 1\n", tries.display()))
        .unwrap();
    fs::remove_file(&tries).unwrap();
    let o = out(gh(&w, &["--", "echo never"]));
    assert_eq!(o.status.code(), Some(125), "{}", text(&o.stderr));
    assert!(text(&o.stderr).contains("index-pack failed"), "{}", text(&o.stderr));
    assert_eq!(fs::read_to_string(&tries).unwrap().lines().count(), 3);
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1, "only the first run started a job");
}

#[test]
fn a_run_goes_though_the_workspace_base_cant_be_moved() {
    let (w, _fake) = world("ids", "");
    // As when another run from this workspace is moving it at the same moment.
    let hook = w.root.join("runs.git/hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nif grep -q ' refs/heads/xt/base/'; then echo 'cannot lock ref' >&2; exit 1; fi\n")
        .unwrap();
    Command::new("chmod").arg("755").arg(&hook).status().unwrap();
    let o = out(gh(&w, &["--", "echo went"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "went\n");
}

#[test]
fn a_run_that_may_not_pay_is_refused_once_the_minutes_are_spent() {
    let (w, fake) = world("ids", "included_minutes = 30\n");
    // 5 minutes plus the job's 10 of steps: it may use 15 of the 30.
    let o = out(gh(&w, &["--paid", "never", "--timeout", "5m", "--", "true"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    // The fake's job ran 90 s, so 2 minutes counted and 28 left; 20 minutes may use 30.
    let o = out(gh(&w, &["--paid", "never", "--timeout", "20m", "--", "true"]));
    assert_eq!(o.status.code(), Some(125));
    let err = text(&o.stderr);
    assert!(err.contains("gh has 28 of its included minutes left this month and this run may use 30"), "{err}");
    assert!(err.contains("it may not pay"), "{err}");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1, "a refused run starts no job");
    // Named without --paid, a target may pay, so it runs.
    let o = out(gh(&w, &["--timeout", "20m", "--", "true"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let left = |t: &str| w.xt(&["left", "gh", "--timeout", t]).output().unwrap();
    let o = left("5m");
    assert_eq!(o.status.code(), Some(0));
    assert!(
        text(&o.stdout).contains(
            "gh: 26 of github's included minutes left this month, 0 of them held back by runs in flight; a run with a timeout of 5m00s may use 15: fits"
        ),
        "{}",
        text(&o.stdout)
    );
    assert_eq!(left("20m").status.code(), Some(2));
}

#[test]
fn a_run_in_flight_holds_back_what_it_may_bill() {
    let (w, fake) = world("ids", "included_minutes = 40\n");
    // A may use 15 (5 minutes plus 10 of steps) while it runs.
    let mut a = gh(&w, &["--paid", "never", "--timeout", "5m", "--", "sleep 30"])
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut a_err = BufReader::new(a.stderr.take().unwrap()).lines();
    for line in a_err.by_ref() {
        if line.unwrap().contains("step: Run") {
            break;
        }
    }
    let left = |t: &str| w.xt(&["left", "gh", "--timeout", t]).output().unwrap();
    let o = left("20m");
    assert_eq!(o.status.code(), Some(1), "30 more don't fit beside A's 15, until A ends: {}", text(&o.stdout));
    assert!(
        text(&o.stdout).contains("40 of github's included minutes left this month, 15 of them held back"),
        "{}",
        text(&o.stdout)
    );
    assert_eq!(left("10m").status.code(), Some(0));
    let usage = text(&w.xt(&["usage"]).output().unwrap().stdout);
    assert!(
        usage.contains("github: 0 runs, 0 minutes counted, 40 of 40 included left (15 held back by runs in flight)"),
        "{usage}"
    );
    // B waits for A's minutes rather than being refused, and runs once A has ended.
    let mut b = gh(&w, &["--paid", "never", "--timeout", "20m", "--", "echo b"])
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut b_err = BufReader::new(b.stderr.take().unwrap()).lines();
    let mut said = Vec::new();
    for line in b_err.by_ref() {
        let line = line.unwrap();
        said.push(line.clone());
        if line.contains("waiting for room") {
            break;
        }
    }
    let said = said.join("\n");
    assert!(said.contains("gh hasn't the included minutes left that this run may use"), "{said}");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1, "B hasn't started a job");
    Command::new("kill").arg("-TERM").arg(a.id().to_string()).status().unwrap();
    assert_eq!(a.wait().unwrap().code(), Some(130));
    let rest: Vec<String> = b_err.map_while(Result::ok).collect();
    let status = b.wait().unwrap();
    assert_eq!(status.code(), Some(0), "{}", rest.join("\n"));
    let mut b_out = String::new();
    std::io::Read::read_to_string(&mut b.stdout.take().unwrap(), &mut b_out).unwrap();
    assert_eq!(b_out, "b\n");
}

/// The xt run id from xt's "run <id> on <target>" line.
fn run_id(o: &Output) -> String {
    let err = text(&o.stderr);
    err.lines()
        .find_map(|l| l.strip_prefix("xt: run ")?.split_whitespace().next().map(String::from))
        .unwrap_or_else(|| panic!("no run id in: {err}"))
}

#[test]
fn a_run_keeps_files_that_a_later_run_starts_with() {
    let (w, fake) = world("ids", "");
    // Build on one runner: leave a file and a directory, copy nothing back.
    let o = out(gh(
        &w,
        &[
            "--keep",
            "out/archive.bin",
            "--keep",
            "more",
            "--",
            "mkdir -p out more && echo built > out/archive.bin && echo x > more/y.txt && echo done",
        ],
    ));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "done\n");
    let built = run_id(&o);
    assert!(text(&o.stderr).contains(&format!("kept files for a later run's --input {built}")), "{}", text(&o.stderr));
    assert!(!w.repo.join("xt-out").exists(), "kept files don't come back");
    // Test on another: the files are where they were left.
    let o = out(gh(&w, &["--input", &built, "--", "cat out/archive.bin more/y.txt"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "built\nx\n");
    let spec: serde_json::Value =
        fake.seen(|s| serde_json::from_str(s.dispatches[1]["inputs"]["spec"].as_str().unwrap()).unwrap());
    // The fake numbers GitHub runs from 1001: the build was the first.
    assert_eq!(spec["input_run_id"], "1001");
    assert_eq!(spec["input_name"], format!("xt-keep-{built}"));
    assert_eq!(fake.seen(|s| s.inputs.clone()), vec![(1001, format!("xt-keep-{built}"))]);
    // The step that gets them uses the job's own token; the command's step never has it.
    let wf = fs::read_to_string("src/kind/github-workflow.yml").unwrap();
    assert!(wf.contains("github-token: ${{ github.token }}") && wf.contains("actions: read"), "{wf}");
    let run_step = wf.split("- name: Run").nth(1).unwrap().split("- name:").next().unwrap();
    assert!(!run_step.contains("token"), "{run_step}");
}

#[test]
fn a_run_that_starts_with_kept_files_runs_on_the_tree_they_were_made_from() {
    let (w, _fake) = world("ids", "");
    fs::write(w.repo.join("a.txt"), "a2\n").unwrap();
    let o = out(gh(&w, &["--dirty=tracked", "--keep", "built", "--", "cat a.txt > built"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let built = run_id(&o);
    // The tree changes while the build runs: the tests still run on the build's tree.
    fs::write(w.repo.join("a.txt"), "a3\n").unwrap();
    let o = out(gh(&w, &["--dirty=tracked", "--input", &built, "--", "cat built a.txt"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "a2\na2\n");
    assert!(text(&o.stderr).contains(&format!("({built}'s tree)")), "{}", text(&o.stderr));
    // --ref still names the tree when given: here HEAD's.
    let o = out(gh(&w, &["--ref", "HEAD", "--input", &built, "--", "cat a.txt"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "a1\n");
}

#[test]
fn input_needs_a_run_that_kept_files_on_the_same_runs_repository() {
    let (w, _fake) = world("ids", "");
    let mut cfg = fs::read_to_string(&w.config).unwrap();
    let gh_block = cfg.split("[targets.gh]").nth(1).unwrap().to_string();
    cfg.push_str(&format!("\n[targets.other]{}", gh_block.replace("repo = \"o/r\"", "repo = \"o/other\"")));
    fs::write(&w.config, cfg).unwrap();
    let refused = |args: &[&str], why: &str| {
        let o = out(gh(&w, args));
        assert_eq!(o.status.code(), Some(125), "{}", text(&o.stderr));
        assert!(text(&o.stderr).contains(why), "{}", text(&o.stderr));
    };
    // A failed command keeps nothing.
    let o = out(gh(&w, &["--keep", "a.txt", "--", "exit 3"]));
    assert_eq!(o.status.code(), Some(3));
    refused(&["--input", &run_id(&o), "--", "true"], "that run didn't succeed (done, exit 3)");
    // A run that wasn't asked to keep anything.
    let o = out(gh(&w, &["--", "true"]));
    refused(&["--input", &run_id(&o), "--", "true"], "that run kept no files (--keep)");
    // Another runs repository can't fetch them.
    let o = out(gh(&w, &["--keep", "a.txt", "--", "true"]));
    let kept = run_id(&o);
    let mut cmd = w.xt(&["run", "-t", "other", "--input", &kept, "--", "true"]);
    cmd.env("GITHUB_TOKEN", TOKEN).env("XT_POLL_MS", "100");
    let o = out(cmd);
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("other uses another runs repository than o/r, where run"), "{}", text(&o.stderr));
    // Only a github target keeps files.
    let o = out(w.xt(&["run", "-t", "box", "--keep", "a.txt", "--", "true"]));
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("keeps files between runs only on a github target"), "{}", text(&o.stderr));
    refused(&["--keep", "../a.txt", "--", "true"], "--keep \"../a.txt\": a path relative to the command's directory");
}

#[test]
fn a_github_targets_job_stops_at_its_max_job_minutes() {
    let (w, fake) = world("ids", "max_job_minutes = 30\n");
    let o = out(gh(&w, &["--", "true"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    let o = out(gh(&w, &["--timeout", "25m", "--", "true"]));
    assert_eq!(o.status.code(), Some(125), "25 minutes and 10 of steps don't fit in 30");
    let spec: serde_json::Value =
        fake.seen(|s| serde_json::from_str(s.dispatches[0]["inputs"]["spec"].as_str().unwrap()).unwrap());
    assert_eq!(spec["timeout_minutes"], 30);
}

#[test]
fn runs_one_after_another_on_two_targets_of_a_provider_must_fit_together() {
    let (w, fake) = world("ids", "included_minutes = 100\nminute_rate = 2\n");
    let mut cfg = fs::read_to_string(&w.config).unwrap();
    cfg.push_str(&format!(
        "\n[targets.gh4]\nkind = \"github\"\nrepo = \"o/r\"\nruns_on = \"small\"\napi_url = \"{}\"\npush_url = \"{}\"\nauto = false\nincluded_minutes = 100\n",
        fake.url,
        fake.runs_repo.display()
    ));
    fs::write(&w.config, cfg).unwrap();
    let left = |ts: &[&str], t: &str| {
        let mut args = vec!["left"];
        args.extend_from_slice(ts);
        args.extend_from_slice(&["--timeout", t]);
        w.xt(&args).output().unwrap()
    };
    // 20 minutes plus 10 of steps: 60 on gh (2 a minute) and 30 on gh4, 90 of the 100.
    let o = left(&["gh", "gh4"], "20m");
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stdout));
    assert_eq!(
        text(&o.stdout),
        "gh then gh4: 100 of github's included minutes left this month, 0 of them held back by runs in flight; runs with a timeout of 20m00s each may use together 90: fits\n"
    );
    // 30 minutes: 80 and 40 each fit alone, but not one after the other.
    assert_eq!(left(&["gh"], "30m").status.code(), Some(0));
    assert_eq!(left(&["gh4"], "30m").status.code(), Some(0));
    let o = left(&["gh", "gh4"], "30m");
    assert_eq!(o.status.code(), Some(2), "{}", text(&o.stdout));
    assert!(text(&o.stdout).ends_with("may use together 120: doesn't fit this month\n"), "{}", text(&o.stdout));
    // A short build then long tests: 10 + 10 minutes on gh (40) and 40 + 10 on gh4 (50).
    let o = w.xt(&["left", "gh", "gh4", "--timeout", "10m", "--timeout", "40m"]).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stdout));
    assert!(
        text(&o.stdout).contains("runs with timeouts of 10m00s then 40m00s may use together 90: fits"),
        "{}",
        text(&o.stdout)
    );
    let o = w.xt(&["left", "gh", "gh4", "--timeout", "10m", "--timeout", "40m", "--timeout", "1h"]).output().unwrap();
    assert_eq!(o.status.code(), Some(125), "three timeouts for two targets: {}", text(&o.stderr));
}

#[test]
fn rejected_cancel_stays_reserved_and_recovery_bills_once_at_the_original_rate() {
    let (w, fake) = world("reject-cancel", "included_minutes = 80\nminute_rate = 2\nslots = 1\n");
    let mut child = gh(&w, &["--timeout", "5m", "--", "true"]).stderr(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    assert!(lines.by_ref().any(|l| l.unwrap().contains("step: Run")));
    assert!(Command::new("kill").arg("-TERM").arg(child.id().to_string()).status().unwrap().success());
    assert_eq!(child.wait().unwrap().code(), Some(130));
    let id = fake.seen(|s| s.dispatches[0]["inputs"]["run"].as_str().unwrap().to_owned());
    let cancel = || w.xt(&["cancel", &id]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    let left = || w.run(&["left", "gh", "--timeout", "5m"]);
    assert_eq!(left().status.code(), Some(1), "an unconfirmed cancel keeps its slot");
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, cfg.replace("o/r", "other/repo")).unwrap();
    let changed = cancel();
    assert_eq!(changed.status.code(), Some(125));
    assert!(text(&changed.stderr).contains("destination changed"), "{}", text(&changed.stderr));
    assert_eq!(fake.seen(|s| s.cancels.len()), 1, "never cancel on the changed target");
    fs::write(&w.config, cfg.replace("minute_rate = 2", "minute_rate = 1")).unwrap();
    let usage = || text(&w.run(&["usage"]).stdout);
    let pending = usage();
    assert!(pending.contains("30 held back") && pending.contains(&id), "{pending}");
    let checked = w.xt(&["reconcile"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    assert_eq!(checked.status.code(), Some(1), "{}", text(&checked.stderr));
    assert_eq!(fake.seen(|s| s.cancels.len()), 1, "reconcile never cancels");
    assert_eq!(cancel().status.code(), Some(125));
    fake.finish_pending();
    let path = w.state.join("runs").join(&id).join("meta.json");
    let before = fs::read(&path).unwrap();
    let recovered = cancel();
    assert!(recovered.status.success(), "{}", text(&recovered.stderr));
    assert_eq!(left().status.code(), Some(0));
    // Simulate a crash after the receipt was appended and before the final
    // state transition. The charge must be neither reserved nor billed twice.
    fs::write(path, before).unwrap();
    let receipt = usage();
    assert!(!receipt.contains("held back"), "{receipt}");
    assert!(cancel().status.success());
    let final_usage = usage();
    assert!(final_usage.contains("github: 1 runs, 4 minutes counted, 76 of 80 included left"), "{final_usage}");
    assert_eq!(fake.seen(|s| (s.dispatches.len(), s.cancels.len())), (1, 2));
}

#[test]
fn delayed_receipt_preserves_a_known_command_exit_without_cancelling_or_rerunning() {
    let (w, fake) = world("missing-time", "included_minutes = 30\nslots = 1\n");
    let out = out(gh(&w, &["--timeout", "5m", "--", "echo done; exit 7"]));
    assert_eq!(out.status.code(), Some(7), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "done\n");
    let id = fake.seen(|s| s.dispatches[0]["inputs"]["run"].as_str().unwrap().to_owned());
    let check = || w.xt(&["reconcile", &id]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    assert_eq!(check().status.code(), Some(1));
    assert_eq!(w.run(&["left", "gh", "--timeout", "5m"]).status.code(), Some(1));
    fake.publish_times();
    let settled = check();
    assert!(settled.status.success(), "{}", text(&settled.stderr));
    assert!(check().status.success(), "a second check is harmless");
    assert!(text(&w.run(&["ps", "--all"]).stdout).contains("exit 7"));
    assert_eq!(w.run(&["left", "gh", "--timeout", "5m"]).status.code(), Some(0));
    assert!(text(&w.run(&["usage"]).stdout).contains("github: 1 runs, 2 minutes counted"));
    assert_eq!(fake.seen(|s| (s.dispatches.len(), s.cancels.len())), (1, 0));
}

fn install_receive_hook(w: &World, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let hook = w.root.join("runs.git/hooks/pre-receive");
    fs::write(&hook, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    hook
}

fn refuse_delete(w: &World) -> std::path::PathBuf {
    install_receive_hook(
        w,
        r#"while read -r old new name; do
        case "$new" in *[!0]*) ;; *) echo "deletion refused" >&2; exit 1;; esac
    done"#,
    )
}

#[test]
fn failed_branch_cleanup_holds_the_slot_until_a_waiter_recovers_it() {
    let (w, fake) = world("ids", "slots = 1\nincluded_minutes = 100\n");
    let hook = refuse_delete(&w);
    let first = out(gh(&w, &["--timeout", "1m", "--", "exit 7"]));
    assert_eq!(first.status.code(), Some(7), "{}", text(&first.stderr));
    assert!(text(&first.stderr).contains("scratch branch cleanup pending"));
    assert_eq!(w.run(&["left", "gh", "--timeout", "1m"]).status.code(), Some(1));
    let usage = text(&w.run(&["usage"]).stdout);
    assert!(usage.contains("2 minutes counted") && !usage.contains("held back"), "{usage}");
    fs::remove_file(hook).unwrap();
    let mut next = gh(&w, &["--timeout", "1m", "--", "echo second"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    common::wait_until("a queued caller recovers the slot", || next.try_wait().unwrap().is_some());
    let second = next.wait_with_output().unwrap();
    assert_eq!(second.status.code(), Some(0), "{}", text(&second.stderr));
    assert_eq!(text(&second.stdout), "second\n");
    assert!(text(&w.run(&["ps", "--all"]).stdout).contains("exit 7"));
    assert_eq!(branches(&fake), "refs/heads/xt/base/app");
    assert_eq!(fake.seen(|s| (s.dispatches.len(), s.cancels.len())), (2, 0));
    assert!(text(&w.run(&["usage"]).stdout).contains("4 minutes counted"));
}

#[test]
fn sweep_refuses_a_moved_branch_and_unrecorded_refs_even_with_a_matching_tip() {
    let (w, fake) = world("ids", "slots = 1\n");
    let hook = refuse_delete(&w);
    let first = out(gh(&w, &["--", "true"]));
    assert!(first.status.success(), "{}", text(&first.stderr));
    fs::remove_file(hook).unwrap();
    let id = fake.seen(|s| s.dispatches[0]["inputs"]["run"].as_str().unwrap().to_owned());
    let name = format!("refs/heads/xt/{id}");
    let root = &fake.runs_repo;
    let old = git(root, &["rev-parse", &name]);
    git(root, &["update-ref", "refs/heads/xt/unclaimed", &old]);
    git(&w.repo, &["push", root.to_str().unwrap(), &format!("+HEAD:{name}")]);
    let moved = git(root, &["rev-parse", &name]);
    assert_ne!(old, moved);
    let sweep = || w.xt(&["sweep", "gh"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    let result = sweep();
    assert_eq!(result.status.code(), Some(1));
    assert!(text(&result.stderr).contains("different commit"), "{}", text(&result.stderr));
    assert!(text(&result.stdout).contains("xt/unclaimed"), "{}", text(&result.stdout));
    assert_eq!(git(root, &["rev-parse", &name]), moved);
    git(root, &["update-ref", &name, &old, &moved]);
    assert_eq!(sweep().status.code(), Some(1), "the unclaimed branch is still reported");
    assert_eq!(branches(&fake), "refs/heads/xt/base/app\nrefs/heads/xt/unclaimed");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
}

#[test]
fn a_crash_during_push_keeps_the_obligation_until_git_exits() {
    let (w, fake) = world("ids", "slots = 1\n");
    let started = w.root.join("started");
    let resume = w.root.join("resume");
    install_receive_hook(
        &w,
        &format!(
            r#"read -r old new name
        case "$new" in *[!0]*) ;; *) exit 0;; esac
        echo "$name" > '{}'
        i=0
        while [ ! -f '{}' ]; do
          i=$((i + 1))
          [ "$i" -lt 400 ] || exit 1
          sleep 0.05
        done"#,
            started.display(),
            resume.display()
        ),
    );
    let mut client = gh(&w, &["--", "echo never"]).stderr(Stdio::null()).spawn().unwrap();
    common::wait_until("pre-receive reached", || fs::read_to_string(&started).is_ok_and(|n| n.ends_with('\n')));
    let name = fs::read_to_string(started).unwrap().trim().to_owned();
    let id = name.strip_prefix("refs/heads/xt/").unwrap();
    client.kill().unwrap();
    client.wait().unwrap();
    let check = || w.xt(&["reconcile", id]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    let early = check();
    fs::write(&resume, "").unwrap();
    assert_eq!(early.status.code(), Some(1), "{}", text(&early.stderr));
    assert!(text(&early.stderr).contains("push still in progress"), "{}", text(&early.stderr));
    common::wait_until("git publishes after the client exits", || branches(&fake).contains(id));
    common::wait_until("a later check cleans up the orphan", || check().status.success());
    assert_eq!(branches(&fake), "");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    assert!(text(&w.run(&["usage"]).stdout).contains("0 minutes counted"));
}

#[test]
fn one_group_can_match_machine_or_provider_tags_without_weakening_trust() {
    let (w, fake) = world(
        "ids",
        r#"
provider="studio"
included_minutes=2000
tags=["sdk=19.2"]
[providers.studio]
tags=["render","trust:own"]
[providers.local]
tags=["render","sdk=16.10"]
[groups]
builders=["gh","here"]
"#,
    );
    let submit = |needs: &[&str]| {
        let mut cmd = w.xt(&["run", "-t", "builders", "--need", "render"]);
        cmd.env("GITHUB_TOKEN", TOKEN).env("XT_POLL_MS", "100");
        for need in needs {
            cmd.args(["--need", need]);
        }
        cmd.args(["--", "echo $XT_TARGET"]);
        out(cmd)
    };
    let home = submit(&["sdk>=16.2"]);
    assert_eq!(home.status.code(), Some(0), "{}", text(&home.stderr));
    assert_eq!(text(&home.stdout).trim(), "here");
    let refused = submit(&["sdk>=19", "trust:own"]);
    assert_eq!(refused.status.code(), Some(125), "{}", text(&refused.stderr));
    assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    let remote = submit(&["sdk>=19"]);
    assert_eq!(remote.status.code(), Some(0), "{}", text(&remote.stderr));
    assert_eq!(text(&remote.stdout).trim(), "gh");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
}

#[test]
fn connector_contract() {
    let (w, _fake) = world("ids", "");
    common::conformance::check(&w, "gh", "host", "third_party", |args| gh(&w, args));
}

#[test]
fn owned_worker_overflows_to_ci_and_explains_the_paid_proposal_before_dispatch() {
    use serde_json::Value;
    let (w, fake) = world("ids", "included_minutes=17\nprice_per_minute='0.10usd'\n[groups]\nbuilders=['gh','box']");
    // Keep xtd's real slot locks and workspace history. Supply deterministic
    // load telemetry without needing to saturate the machine running the test.
    let transport = w.root.join("load.sh");
    fs::write(
        &transport,
        r#"set -eo pipefail
case "${@: -1}" in
    *" probe "*|*" inventory "*)
        load=$(cat "$(dirname "$0")/load")
        "$@" | sed -E "s/\"cpus\":[0-9]+/\"cpus\":16/;s/\"load_one\":[^,]+/\"load_one\":$load/"
        ;;
    *) exec "$@" ;;
esac
"#,
    )
    .unwrap();
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("ssh = [", &format!("reserve = {{ cpu = 1 }}\nssh = ['bash', '{}', ", transport.display()));
    fs::write(&w.config, cfg).unwrap();
    let probe = |load: f64| {
        fs::write(w.root.join("load"), load.to_string()).unwrap();
        let out = w.run(&["targets", "--probe", "box"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let reading: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reading["cpus"], 16);
        assert_eq!(reading["load_one"].as_f64(), Some(load));
        reading
    };

    fs::write(w.repo.join("a.txt"), "uncommitted\n").unwrap();
    fs::write(w.repo.join("private"), "local only\n").unwrap();
    let submit = || {
        let mut cmd = w.xt(&[
            "run",
            "-t",
            "builders",
            "--ref",
            "HEAD",
            "--paid",
            "ask",
            "--timeout",
            "5m",
            "--",
            "test ! -e private && cat a.txt && echo $XT_TARGET",
        ]);
        cmd.env("GITHUB_TOKEN", TOKEN).env("XT_POLL_MS", "100");
        cmd
    };
    let execute = |target: &str| {
        let o = out(submit());
        assert!(o.status.success(), "{}", text(&o.stderr));
        assert_eq!(text(&o.stdout), format!("a1\n{target}\n"));
        let record = w.run(&["record", &run_id(&o)]);
        assert!(record.status.success(), "{}", text(&record.stderr));
        let signed: Value = serde_json::from_slice(&record.stdout).unwrap();
        let placement = &signed["record"]["placement"];
        assert_eq!(placement["decision"]["target"], target);
        placement.clone()
    };
    probe(0.);
    let cold = execute("box");
    assert_eq!(cold["decision"]["decided_by"], "ownership");
    probe(0.);
    let warm = execute("box");
    assert_eq!(warm["candidates"]["box"]["warm"], true);
    assert_eq!(warm["decision"]["decided_by"], "workspace affinity");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 0);

    let busy = fs::File::open(w.host.join("run/1.lock")).unwrap();
    busy.lock().unwrap();
    assert_eq!(probe(0.)["slots"][0]["busy"], true);
    let full = execute("gh");
    assert_eq!(full["candidates"]["box"]["reason"], "no free slot");
    drop(busy);

    assert_eq!(probe(15.2)["slots"][0]["busy"], false);
    let loaded = execute("gh");
    let reason = &loaded["candidates"]["box"]["reason"];
    assert!(reason.as_str().unwrap().contains("load 15.2 on 16 cores"), "{loaded}");
    assert_eq!(loaded["decision"]["decided_by"], "only fit");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 2);

    // Two 90-second jobs leave 13 minutes. The next job could use 15.
    let child = submit().stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let request: Value = serde_json::from_slice(&fs::read(waiting_approval(&w)).unwrap()).unwrap();
    let id = request["run"].as_str().unwrap();
    let logs = w.run(&["logs", "--placement", id]);
    assert!(logs.status.success(), "{}", text(&logs.stderr));
    let p: Value = serde_json::from_slice(&logs.stdout).unwrap();
    assert_eq!(p["approval"], request);
    assert_eq!(p["approval_state"], "pending");
    assert_eq!(p["proposal"]["target"], "gh");
    assert_eq!(p["proposal"]["included_minutes_left"], 13.);
    assert!(p["decision"].is_null() && p["slot"].is_null());
    assert_eq!(&p["candidates"]["box"]["reason"], reason);
    assert_eq!(p["candidates"]["gh"]["minutes_left"], 13.);
    assert_eq!(p["approval"]["maximum_units"], 15.);
    assert_eq!(p["approval"]["maximum_usd_micros"], 200_000);
    assert_eq!(fake.seen(|s| s.dispatches.len()), 2);
    assert!(w.run(&["approve", id, "--deny"]).status.success());
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(125));
    let last: Value = serde_json::from_slice(&w.run(&["logs", "--placement", id]).stdout).unwrap();
    assert_eq!(last["approval_state"], "denied");
    assert_eq!(last["candidates"], p["candidates"]);
    assert_eq!(fake.seen(|s| s.dispatches.len()), 2);

    // Approval authorises a ceiling. The worker can become free during review.
    let busy = fs::File::open(w.host.join("run/1.lock")).unwrap();
    busy.lock().unwrap();
    assert_eq!(probe(0.)["slots"][0]["busy"], true);
    let child = submit().stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let request: Value = serde_json::from_slice(&fs::read(waiting_approval(&w)).unwrap()).unwrap();
    let id = request["run"].as_str().unwrap();
    assert_eq!(request["target"], "gh");
    drop(busy);
    assert_eq!(probe(0.)["slots"][0]["busy"], false);
    assert!(w.run(&["approve", id]).status.success());
    let completed = child.wait_with_output().unwrap();
    assert!(completed.status.success(), "{}", text(&completed.stderr));
    assert_eq!(text(&completed.stdout), "a1\nbox\n");
    let signed: Value = serde_json::from_slice(&w.run(&["record", id]).stdout).unwrap();
    let placement = &signed["record"]["placement"];
    assert_eq!(placement["decision"]["target"], "box");
    assert!(placement["proposal"].is_null());
    assert_eq!(signed["record"]["charge"]["usd_micros"], 0);
    assert_eq!(fake.seen(|s| s.dispatches.len()), 2);
}

fn waiting_approval(w: &World) -> std::path::PathBuf {
    let pending = || {
        fs::read_dir(w.state.join("runs"))
            .ok()?
            .flatten()
            .map(|p| p.path().join("approval.json"))
            .find(|p| p.exists() && !p.with_file_name("answer.json").exists())
    };
    common::wait_until("cost approval requested", || pending().is_some());
    pending().unwrap()
}

#[test]
fn paid_ask_releases_slot_until_approved_and_denial_is_final() {
    let (w, fake) = world("ids", "slots=1");
    for deny in [true, false] {
        let child = gh(&w, &["--paid", "ask", "--timeout", "5m", "--", "echo asked"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let file = waiting_approval(&w);
        let request: serde_json::Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        let id = request["run"].as_str().unwrap();
        assert_eq!(request["maximum_units"], 15.0);
        assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
        let mut args = vec!["approve", id];
        if deny {
            args.push("--deny");
        }
        let answer = w.run(&args);
        assert!(answer.status.success(), "{}", text(&answer.stderr));
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(if deny { 125 } else { 0 }), "{}", text(&out.stderr));
        assert_eq!(fake.seen(|s| s.dispatches.len()), usize::from(!deny));
        assert!(!w.run(&args).status.success());
    }
}

#[test]
fn agent_budget_reserves_unresolved_jobs_and_binds_one_approval_to_the_issuer() {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::{Value, json};
    let (w, fake) = world("missing-time", "slots=2\nprice_per_minute='0.30usd'");
    let token = common::agent(&w, &["gh"], 5_000_000);
    let usage = || {
        let report = w.run(&["agent", "ls", "--json"]);
        let used = serde_json::from_slice::<Value>(&report.stdout).unwrap()["agents"][0]["usage"].clone();
        let scoped = w.xt(&["rules", "--json"]).env("XT_KEY", &token).output().unwrap();
        assert!(scoped.status.success(), "{}", text(&scoped.stderr));
        assert_eq!(serde_json::from_slice::<Value>(&scoped.stdout).unwrap()["agent"]["usage"], used);
        used
    };
    let cmd = |word: &str| {
        let mut c = gh(&w, &["--timeout", "5m", "--", word]);
        c.env("XT_KEY", &token);
        c
    };
    let first = out(cmd("echo first"));
    assert!(first.status.success(), "{}", text(&first.stderr));
    assert_eq!(usage()["held_usd_micros"], 4_500_000);
    let waiting = cmd("echo second").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let file = waiting_approval(&w);
    let request: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(request["maximum_usd_micros"], 4_500_000);
    assert_eq!(request["over_budget"], true);
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
    let id = request["run"].as_str().unwrap();
    assert!(!w.xt(&["approve", id]).env("XT_KEY", &token).output().unwrap().status.success());
    // Simulate a reply from the disposable issuing device, without touching Keychain.
    let hex = |b: &[u8]| b.iter().map(|v| format!("{v:02x}")).collect::<String>();
    let device = Ed25519KeyPair::from_seed_unchecked(&[22; 32]).unwrap();
    let signer = hex(device.public_key().as_ref());
    let payload = json!(["crosstown/approval/v1", signer, true, request]);
    let signature = hex(device.sign(payload.to_string().as_bytes()).as_ref());
    let answer = json!({"signer":signer,"request":request,"allow":true,"signature":signature});
    fs::write(file.with_file_name("temp"), answer.to_string()).unwrap();
    fs::rename(file.with_file_name("temp"), file.with_file_name("answer.json")).unwrap();
    let result = waiting.wait_with_output().unwrap();
    assert!(result.status.success(), "{}", text(&result.stderr));
    assert_eq!(fake.seen(|s| s.dispatches.len()), 2);
    assert_eq!(usage()["held_usd_micros"], 9_000_000);
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, cfg.replace("0.30usd", "1.00usd")).unwrap();
    fake.publish_times();
    for _ in 0..2 {
        let out = w.xt(&["reconcile"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    assert_eq!(usage(), json!({"runs":2,"spent_usd_micros":1_200_000,"held_usd_micros":0}));
}

#[test]
fn five_dollar_agent_stops_at_its_limit_and_a_forged_approval_cannot_release_it() {
    use serde_json::{Value, json};
    let (w, fake) = world("full-limit", "included_minutes=2\nprice_per_minute='0.50usd'\nmax_job_minutes=12\nslots=1");
    let token = common::agent(&w, &["gh"], 5_000_000);
    let run = || {
        let mut c = gh(&w, &["--paid", "always", "--timeout", "2m", "--", "echo limited"]);
        c.env("XT_KEY", &token).stderr(Stdio::piped()).stdout(Stdio::piped());
        c
    };
    let first = run().output().unwrap();
    assert!(first.status.success(), "{}", text(&first.stderr));
    let report = w.run(&["agent", "ls", "--json"]);
    let data: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(data["agents"][0]["usage"]["spent_usd_micros"], 5_000_000);
    let waiting = run().spawn().unwrap();
    let file = waiting_approval(&w);
    let request: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(request["maximum_usd_micros"], 6_000_000);
    assert_eq!(request["over_budget"], true);
    let forged =
        json!({"request":request,"signer":request["agent"]["issuer"],"allow":true,"signature":"00".repeat(64)});
    fs::write(file.with_file_name("forged"), forged.to_string()).unwrap();
    fs::rename(file.with_file_name("forged"), file.with_file_name("answer.json")).unwrap();
    let result = waiting.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(125));
    assert!(text(&result.stderr).contains("invalid signature"), "{}", text(&result.stderr));
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
}

#[test]
fn job_returns_summary_and_only_requested_artifacts() {
    let (w, _fake) = world("ids", "");
    let receipt = common::conformance::result_bundle(&w, "gh", "provider", |args| gh(&w, args));
    assert!(receipt["github_run"].is_number());
}

#[test]
fn mcp_waits_for_spend_approval_while_answering_other_requests() {
    use serde_json::json;
    let (w, fake) = world("ids", "slots=1");
    let mut c = common::mcp::Client::new(w.xt(&["mcp"]).env("GITHUB_TOKEN", TOKEN).env("XT_POLL_MS", "100"));
    c.start(71, "xt_run", json!({"target":"gh","paid":"ask","timeout":"5m","command":["echo","paid"]}));
    let file = waiting_approval(&w);
    let request: serde_json::Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    let id = request["run"].as_str().unwrap();
    assert_eq!(c.json("xt_ps", json!({}))["runs"][0]["id"], id);
    let p = c.json("xt_logs", json!({"run":id,"placement":true}));
    assert_eq!(p["approval"], request);
    assert_eq!(p["proposal"]["target"], "gh");
    assert_eq!(p["candidates"]["gh"]["maximum_units"], 15.);
    assert!(p["decision"].is_null());
    assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    assert!(w.run(&["approve", id]).status.success());
    let out = c.read();
    assert_eq!(out["id"], 71);
    assert_eq!(out["result"]["structuredContent"]["stdout"], "paid\n", "{out}");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
}

fn spending(w: &World) -> serde_json::Value {
    let out = w.run(&["usage", "--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn faster_matching_offer_wins_the_tie_without_contacting_the_slower_provider() {
    let (w, fake) = world(
        "ids",
        r#"provider="studio"
slots=4
priority=10
included_minutes=100
[providers.studio]
start_time="1m30s""#,
    );
    let mut config = fs::read_to_string(&w.config).unwrap();
    let settings = config.split_once("[targets.gh]").unwrap().1.split_once("[providers.studio]").unwrap().0;
    let faster = settings
        .replace("slots=4", "slots=1")
        .replace("priority=10", "priority=0")
        .replace("ubuntu-latest", "fast-runner");
    config.push_str(&format!("\n[targets.fast]\n{faster}\nstart_time='4s'\n[groups]\nbuilds=['gh','fast']\n"));
    fs::write(&w.config, config).unwrap();
    let out = w
        .xt(&["run", "-t", "builds", "--paid", "never", "--timeout", "3m", "--", "echo $XT_TARGET"])
        .env("GITHUB_TOKEN", TOKEN)
        .env("XT_POLL_MS", "100")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "fast\n");
    let signed: serde_json::Value = serde_json::from_slice(&w.run(&["record", &run_id(&out)]).stdout).unwrap();
    let place = &signed["record"]["placement"];
    assert_eq!(place["decision"]["decided_by"], "start time");
    assert_eq!(place["candidates"]["gh"]["startup"]["seconds"], 90);
    assert_eq!(place["candidates"]["fast"]["startup"]["seconds"], 4);
    assert_eq!(place["candidates"]["gh"]["reason"], "lost on start time");
    let spec: serde_json::Value = fake.seen(|s| {
        assert_eq!(s.dispatches.len(), 1);
        serde_json::from_str(s.dispatches[0]["inputs"]["spec"].as_str().unwrap()).unwrap()
    });
    assert_eq!(spec["runs_on"], "fast-runner");
}

#[test]
fn placement_prices_the_full_minimum_before_start_time_and_approval() {
    use serde_json::Value;
    let (w, fake) = world(
        "ids",
        r#"minimum_minutes=1440
price_per_minute="0.001usd"
included_minutes=2
start_time="1s"
priority=90"#,
    );
    let config = fs::read_to_string(&w.config).unwrap();
    let other = config
        .split_once("[targets.gh]")
        .unwrap()
        .1
        .replace("minimum_minutes=1440", "minimum_minutes=20")
        .replace("0.001usd", "0.01usd")
        .replace("1s", "40s")
        .replace("priority=90", "priority=1");
    fs::write(&w.config, format!("{config}\n[targets.short]\n{other}\n[groups]\npool=['gh','short']\n")).unwrap();
    let before = w.run(&["left", "short", "--timeout", "2m"]);
    assert_eq!(before.status.code(), Some(2), "{}", text(&before.stderr));
    assert!(text(&before.stdout).contains("minimum billing period 20m"));
    assert!(text(&before.stdout).contains("$0.180000 USD"));
    let client = w
        .xt(&["run", "-t", "pool", "--paid", "ask", "--timeout", "2m", "--", "echo $XT_TARGET"])
        .env("GITHUB_TOKEN", TOKEN)
        .env("XT_POLL_MS", "100")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let request: Value = serde_json::from_slice(&fs::read(waiting_approval(&w)).unwrap()).unwrap();
    assert_eq!(request["target"], "short");
    assert_eq!(request["minimum_minutes"], 20);
    assert_eq!(request["maximum_units"], 20.0);
    assert_eq!(request["maximum_usd_micros"], 180000);
    assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    let id = request["run"].as_str().unwrap();
    assert!(w.run(&["approve", id]).status.success());
    let out = client.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "short\n");
    let signed: Value = serde_json::from_slice(&w.run(&["record", id]).stdout).unwrap();
    let place = &signed["record"]["placement"];
    assert_eq!(place["decision"]["decided_by"], "maximum charge");
    assert_eq!(place["candidates"]["gh"]["maximum_usd_micros"], 1438000);
    assert_eq!(place["candidates"]["short"]["maximum_usd_micros"], request["maximum_usd_micros"]);
    assert_eq!(place["candidates"]["short"]["startup"]["seconds"], 40);
    assert_eq!(signed["record"]["charge"]["usd_micros"], 180000);
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
}

#[test]
fn concurrent_budget_checks_include_minimums_then_settle_once_at_the_reserved_rate() {
    let (w, fake) = world(
        "missing-time",
        r#"slots=2
price_per_minute='0.20usd'
minimum_minutes=20
[members.matt]
devices=['local']
team='build'
budget='6usd'
[teams.build]
budget='5usd'"#,
    );
    let spawn = |line: &str| {
        gh(&w, &["--timeout", "5m", "--", line]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    };
    let a = spawn("echo one");
    let b = spawn("echo two");
    let file = waiting_approval(&w);
    let request: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(request["maximum_units"], 20.0);
    assert_eq!(request["maximum_usd_micros"], 4_000_000);
    assert_eq!(request["limits"][0]["scope"], "member");
    assert_eq!(request["limits"][0]["remaining_usd_micros"], 2_000_000);
    assert_eq!(request["limits"][1]["scope"], "team");
    assert_eq!(request["limits"][1]["remaining_usd_micros"], 1_000_000);
    common::wait_until("one dispatch", || fake.seen(|s| s.dispatches.len()) == 1);
    let report = spending(&w);
    assert_eq!(report["teams"]["build"]["held_usd_micros"], 4_000_000);
    assert_eq!(report["pending"].as_array().unwrap().len(), 1);
    let id = request["run"].as_str().unwrap();
    let answer = w.run(&["approve", id]);
    assert!(answer.status.success(), "{}", text(&answer.stderr));
    for client in [a, b] {
        let o = client.wait_with_output().unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
    }
    assert_eq!(fake.seen(|s| s.dispatches.len()), 2);
    let report = spending(&w);
    assert_eq!(report["members"]["matt"]["held_usd_micros"], 8_000_000);
    assert_eq!(report["targets"]["gh"]["held_minutes"], 40.0);
    assert_eq!(report["pending"].as_array().unwrap().len(), 2);
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, cfg.replace("minimum_minutes=20", "minimum_minutes=1").replace("0.20usd", "1usd")).unwrap();
    fake.publish_times();
    for _ in 0..2 {
        let o = w.xt(&["reconcile"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
    }
    let report = spending(&w);
    for row in [&report["teams"]["build"], &report["members"]["matt"], &report["targets"]["gh"]] {
        assert_eq!(row["runs"], 2);
        assert_eq!(row["billed_minutes"], 40.0);
        assert_eq!(row["spent_usd_micros"], 8_000_000);
        assert_eq!(row["held_usd_micros"], 0);
    }
    assert_eq!(report["pending"], serde_json::json!([]));
    let record: serde_json::Value = serde_json::from_slice(&w.run(&["record", id]).stdout).unwrap();
    assert_eq!(record["record"]["account"]["team"], "build");
    assert_eq!(record["record"]["charge"]["usd_micros"], 4_000_000);
}

#[test]
fn member_spend_and_agent_spend_share_the_same_team_cap() {
    let (w, fake) = world(
        "full-limit",
        r#"slots=2
price_per_minute='0.50usd'
max_job_minutes=12
[members.owner]
devices=['local']
team='tools'
budget='20usd'
[teams.tools]
budget='10usd'"#,
    );
    let first = out(gh(&w, &["--", "echo member"]));
    assert!(first.status.success(), "{}", text(&first.stderr));
    let key = common::agent(&w, &["gh"], 20_000_000);
    let waiting = gh(&w, &["--", "echo agent"])
        .env("XT_KEY", &key)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let file = waiting_approval(&w);
    let request: serde_json::Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(request["limits"].as_array().unwrap().len(), 1);
    assert_eq!(request["limits"][0]["scope"], "team");
    assert_eq!(request["limits"][0]["remaining_usd_micros"], 4_000_000);
    assert_eq!(request["agent"]["name"], "builder");
    assert_eq!(spending(&w)["members"]["owner"]["spent_usd_micros"], 6_000_000);
    let cancel = w.run(&["cancel", request["run"].as_str().unwrap()]);
    assert!(cancel.status.success(), "{}", text(&cancel.stderr));
    assert_eq!(waiting.wait_with_output().unwrap().status.code(), Some(130));
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
}

#[test]
fn unpriced_or_unassigned_ci_cannot_bypass_a_member_budget() {
    for (config, reason) in [
        ("[members.matt]\ndevices=['local']\nbudget='0usd'", "price_per_minute"),
        (
            "price_per_minute='0.50usd'\n[members.another]\ndevices=['d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a']\nbudget='0usd'",
            "no member configured",
        ),
    ] {
        let (w, fake) = world("ids", config);
        let o = out(gh(&w, &["--", "echo denied"]));
        assert_eq!(o.status.code(), Some(125), "{}", text(&o.stderr));
        assert!(text(&o.stderr).contains(reason), "{}", text(&o.stderr));
        assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    }
}

#[test]
fn monthly_grants_reset_while_legacy_grants_keep_their_lifetime_spend() {
    use serde_json::{Value, json};
    for monthly in [false, true] {
        let (w, fake) = world("ids", "price_per_minute='0.10usd'\nslots=1");
        let token = common::agent_period(&w, &["gh"], 1_500_000, monthly);
        let roster: Value =
            serde_json::from_slice(&fs::read(w.state.join("identity/roster-00000000000000000001.json")).unwrap())
                .unwrap();
        let grant = &roster["agents"][0];
        let key = grant["key"].as_str().unwrap();
        let prior = json!({"principal":{"key":key,"name":"builder","issuer":grant["issuer"]},
          "run":"old-job","target":"gh","provider":"github","seconds":42,"billed_minutes":1,"usd_micros":1_500_000});
        fs::create_dir_all(w.state.join("ledger")).unwrap();
        fs::write(w.state.join("ledger/2001-12.jsonl"), prior.to_string()).unwrap();
        let history = w.run(&["usage", "--month", "2001-12", "--json"]);
        assert!(history.status.success(), "{}", text(&history.stderr));
        assert_eq!(
            serde_json::from_slice::<Value>(&history.stdout).unwrap()["agents"][key]["spent_usd_micros"],
            1_500_000
        );
        assert_eq!(w.run(&["usage", "--month", "../data", "--json"]).status.code(), Some(125));
        let info = w.run(&["agent", "ls", "--json"]);
        let used: Value = serde_json::from_slice(&info.stdout).unwrap();
        assert_eq!(used["agents"][0]["usage"]["spent_usd_micros"], if monthly { 0 } else { 1_500_000 });
        let waiting = gh(&w, &["--timeout", "5m", "--", "echo monthly"])
            .env("XT_KEY", token)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if monthly {
            let result = waiting.wait_with_output().unwrap();
            assert!(result.status.success(), "{}", text(&result.stderr));
            assert_eq!(spending(&w)["agents"][key]["spent_usd_micros"], 200_000);
            assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
        } else {
            let request: Value = serde_json::from_slice(&fs::read(waiting_approval(&w)).unwrap()).unwrap();
            assert_eq!(request["limits"][0]["period"], "lifetime");
            assert_eq!(request["limits"][0]["remaining_usd_micros"], 0);
            let id = request["run"].as_str().unwrap();
            assert!(w.run(&["cancel", id]).status.success());
            assert_eq!(waiting.wait_with_output().unwrap().status.code(), Some(130));
            let placement: Value = serde_json::from_slice(&w.run(&["logs", "--placement", id]).stdout).unwrap();
            assert_eq!(placement["approval_state"], "cancelled");
            assert!(placement["decision"].is_null());
            assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
        }
    }
}

#[test]
#[ignore = "requires jj on PATH and a loopback port"]
fn jujutsu_ci_policy_workflows_and_scratch_branch_cleanup() {
    let (mut w, fake) = world("ids", "");
    common::jujutsu::init(&mut w, false);
    let send = |args: &[&str]| {
        let mut cmd = gh(&w, args);
        common::jujutsu::setup(&mut cmd, &w);
        out(cmd)
    };
    fs::write(w.repo.join("a.txt"), "edited\n").unwrap();
    let denied = send(&["--", "true"]);
    assert_eq!(denied.status.code(), Some(125));
    assert!(text(&denied.stderr).contains("takes committed work only"));
    let tracked = send(&["--dirty=tracked", "--", "cat a.txt"]);
    assert_eq!(common::jujutsu::check(tracked), "edited\n");
    fs::write(w.repo.join("extra.txt"), "extra\n").unwrap();
    let new = send(&["--dirty=tracked", "--", "true"]);
    assert_eq!(new.status.code(), Some(125));
    assert!(text(&new.stderr).contains("untracked files"), "{}", text(&new.stderr));
    let key = w.repo.join("sub/.env.local");
    fs::write(&key, "synthetic").unwrap();
    let secret = send(&["--dirty", "--", "true"]);
    assert_eq!(secret.status.code(), Some(125));
    assert!(text(&secret.stderr).contains("look like secrets"));
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
    fs::remove_file(key).unwrap();
    fs::create_dir_all(w.repo.join(".github/workflows")).unwrap();
    fs::write(w.repo.join(".github/workflows/untrusted.yml"), "on: push\n").unwrap();
    let dirty = send(&["--dirty", "--", "test ! -e .github/workflows && test ! -e .jj && cat a.txt extra.txt"]);
    assert_eq!(common::jujutsu::check(dirty), "edited\nextra\n");
    let clean = send(&["--ref", "@-", "--", "test ! -e extra.txt && cat a.txt"]);
    assert_eq!(common::jujutsu::check(clean), "a1\n");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 3);
    let refs = branches(&fake);
    assert!(refs.starts_with("refs/heads/xt/base/") && refs.lines().count() == 1, "{refs}");
}

const ACCOUNT: &str = r#"slots=2
included_minutes=30
price_per_minute='0.006usd'
[providers.github]
billing='org:o'
reconcile_usage=true"#;

#[test]
fn refresh_usage_reads_only_the_selected_billing_pool() {
    let (w, fake) = world("bill-failure", ACCOUNT);
    assert!(w.run(&["hold", "gh"]).status.success());
    let read = || w.xt(&["usage", "--refresh", "gh"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    let fresh = read();
    assert!(fresh.status.success(), "{}", text(&fresh.stderr));
    assert!(text(&fresh.stdout).contains("19.00 of 30.00 included minutes available"));
    let failed = read();
    assert_eq!(failed.status.code(), Some(1));
    assert!(text(&failed.stdout).contains("last known bill and ledger"));
    assert_eq!(fake.seen(|s| s.bills.len()), 2);
    assert!(fake.seen(|s| s.dispatches.is_empty()));
}

#[test]
fn bill_reconciles_separate_repositories_and_keeps_the_previous_floor_when_unavailable() {
    let (w, fake) = world("bill-failure", ACCOUNT);
    assert_eq!(spending(&w)["allowances"]["github"]["source"], "ledger");
    assert!(fake.seen(|s| s.bills.is_empty()));
    let left = |timeout: &str| w.xt(&["left", "gh", "--timeout", timeout]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    let a = left("9m");
    assert_eq!(a.status.code(), Some(0), "{}", text(&a.stderr));
    assert!(text(&a.stdout).contains("19.00 of 30.00 included minutes available"), "{}", text(&a.stdout));
    assert_eq!(left("10m").status.code(), Some(2));
    let out = out(gh(&w, &["--paid", "never", "--timeout", "10m", "--", "echo unexpected"]));
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(branches(&fake).is_empty());
    assert!(fake.seen(|s| s.dispatches.is_empty()));
    let report = spending(&w);
    let balance = &report["allowances"]["github"];
    assert_eq!(balance["reported_runs"], 2.0);
    assert_eq!(balance["outside"], 9.0);
    assert_eq!(balance["used"], 11.0);
    assert_eq!(balance["available"], 19.0);
    assert!(w.run(&["usage", "--month", "2001-01", "--json"]).status.success());
    let calls = fake.seen(|s| s.bills.clone());
    assert_eq!(calls.len(), 1);
    assert!(calls[0].starts_with("/organizations/o/settings/billing/usage?year="));
    let refresh = w.xt(&["usage"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    let msg = text(&refresh.stdout);
    assert!(msg.contains("last known bill and ledger") && !msg.contains("private-error"), "{msg}");
    assert_eq!(spending(&w)["allowances"]["github"]["refresh_failed"], true);
    assert_eq!(left("10m").status.code(), Some(2));
    assert_eq!(fake.seen(|s| s.bills.len()), 2);
}

#[test]
fn bill_uses_one_read_for_competing_clients_and_holds_the_maximum_across_sibling_targets() {
    let (w, fake) = world("bill-ok", ACCOUNT);
    let mut cfg = fs::read_to_string(&w.config).unwrap();
    let second = cfg.split_once("[targets.gh]").unwrap().1.split_once("[providers.github]").unwrap().0.to_owned();
    cfg.push_str(&format!("\n[targets.faster]\n{second}\nminute_rate=1.5\n"));
    fs::write(&w.config, cfg).unwrap();
    let children: Vec<_> = (0..5)
        .map(|_| {
            w.xt(&["left", "faster", "--timeout", "3m"])
                .env("GITHUB_TOKEN", TOKEN)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for c in children {
        let out = c.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{}", text(&out.stdout));
    }
    assert_eq!(fake.seen(|s| s.bills.len()), 1);
    let a = gh(&w, &["--paid", "never", "--timeout", "5m", "--", "sleep 2"])
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    common::wait_until("pool reservation", || spending(&w)["allowances"]["github"]["held"] == 15.0);
    assert_eq!(w.run(&["left", "faster", "--timeout", "2m"]).status.code(), Some(1));
    let done = a.wait_with_output().unwrap();
    assert!(done.status.success(), "{}", text(&done.stderr));
    let signed: serde_json::Value = serde_json::from_slice(&w.run(&["record", &run_id(&done)]).stdout).unwrap();
    let candidate = &signed["record"]["placement"]["candidates"]["gh"];
    assert_eq!(candidate["allowance"]["source"], "bill and ledger");
    assert_eq!(candidate["minutes_left"], 19.0);
    assert!(!signed.to_string().contains("elsewhere"));
    assert_eq!(spending(&w)["allowances"]["github"]["available"], 19.0);
    let o = out(gh(&w, &["--paid", "never", "--timeout", "4m", "--", "true"]));
    assert!(o.status.success(), "{}", text(&o.stderr));
    let report = spending(&w);
    assert_eq!(report["allowances"]["github"]["ledger"], 4.0);
    assert_eq!(report["allowances"]["github"]["available"], 17.0);
    assert_eq!(fake.seen(|s| s.bills.len()), 1);
}

#[test]
fn bill_rejects_invalid_accounts_and_ambiguous_units_before_any_provider_call() {
    for extra in [
        ACCOUNT.replace("org:o", "org:tenant"),
        ACCOUNT.replace("org:o", "org:o/../x"),
        ACCOUNT.replace("price_per_minute='0.006usd'", ""),
        ACCOUNT.replace("included_minutes=30", ""),
    ] {
        let (w, fake) = world("ids", &extra);
        let o = w.xt(&["left", "gh"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
        assert_eq!(o.status.code(), Some(125), "{}", text(&o.stderr));
        assert!(fake.seen(|s| s.bills.is_empty()));
    }
}

#[test]
fn bill_failure_with_no_observation_labels_the_local_ledger_fallback() {
    let (w, fake) = world("bill-malformed", ACCOUNT);
    let o = w.xt(&["left", "gh", "--timeout", "20m"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let snapshot = spending(&w);
    let b = &snapshot["allowances"]["github"];
    assert_eq!(b["source"], "ledger");
    assert_eq!(b["refresh_failed"], true);
    assert_eq!(b["available"], 30.0);
    assert_eq!(fake.seen(|s| s.bills.len()), 1);
}

#[test]
fn bill_changes_group_placement_and_the_approval_quote_without_dispatching_denied_work() {
    let (w, fake) = world("bill-ok", ACCOUNT);
    let mut config = fs::read_to_string(&w.config).unwrap();
    config.push_str(&format!(
        r#"
[targets.alternate]
kind="github"
repo="other/account"
provider="other"
runs_on="other-runner"
api_url="{}"
push_url="{}"
included_minutes=22
auto=false

[groups]
pick=["gh","alternate"]
"#,
        fake.url,
        fake.runs_repo.display()
    ));
    fs::write(&w.config, config).unwrap();
    let selected = w
        .xt(&["run", "-t", "pick", "--paid", "never", "--timeout", "10m", "--", "echo $XT_TARGET"])
        .env("GITHUB_TOKEN", TOKEN)
        .env("XT_POLL_MS", "100")
        .output()
        .unwrap();
    assert!(selected.status.success(), "{}", text(&selected.stderr));
    assert_eq!(text(&selected.stdout), "alternate\n");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
    let request = gh(&w, &["--paid", "ask", "--timeout", "10m", "--", "echo declined"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let details: serde_json::Value = serde_json::from_slice(&fs::read(waiting_approval(&w)).unwrap()).unwrap();
    assert_eq!(details["maximum_usd_micros"], 6000);
    let id = details["run"].as_str().unwrap();
    assert!(w.run(&["approve", id, "--deny"]).status.success());
    assert_eq!(request.wait_with_output().unwrap().status.code(), Some(125));
    assert_eq!(fake.seen(|s| s.dispatches.len()), 1);
}

#[test]
fn bill_refresh_during_approval_requires_a_new_decision_before_dispatch() {
    let (w, fake) = world("bill-rises", ACCOUNT);
    let child = gh(&w, &["--paid", "ask", "--timeout", "10m", "--", "echo no"])
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pending = waiting_approval(&w);
    let current = || -> serde_json::Value { serde_json::from_slice(&fs::read(&pending).unwrap()).unwrap() };
    let first = current();
    let id = first["run"].as_str().unwrap();
    assert_eq!(first["maximum_usd_micros"], 6000);
    let placement =
        || -> serde_json::Value { serde_json::from_slice(&w.run(&["logs", "--placement", id]).stdout).unwrap() };
    let original = placement();
    assert_eq!(original["approval"], first);
    let refresh = w.xt(&["usage"]).env("GITHUB_TOKEN", TOKEN).output().unwrap();
    assert!(refresh.status.success(), "{}", text(&refresh.stderr));
    assert_eq!(spending(&w)["allowances"]["github"]["available"], 14.0);
    assert!(w.run(&["approve", id]).status.success());
    common::wait_until("revised maximum after fresh bill", || current()["maximum_usd_micros"] == 36000);
    assert_eq!(current()["run"], id);
    let revised = placement();
    assert_eq!(revised["approval"], current());
    assert_ne!(revised["approval_revision"], original["approval_revision"]);
    assert_eq!(revised["proposal"]["included_minutes_left"], 14.);
    assert_eq!(revised["approval_state"], "pending");
    assert!(fake.seen(|s| s.dispatches.is_empty()));
    assert!(w.run(&["approve", id, "--deny"]).status.success());
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(125));
    assert!(fake.seen(|s| s.dispatches.is_empty()));
    assert!(branches(&fake).is_empty());
}
