mod common;

use std::{
    fs,
    io::{BufRead, BufReader},
    process::Stdio,
    time::{Duration, Instant},
};

use common::{World, alive_group, git, text, wait_until};

#[test]
fn doctor_checks_the_worker_platform_before_recommending_dispatch() {
    let w = World::new("");
    let foreign = if cfg!(target_os = "linux") { "Darwin arm64" } else { "Linux aarch64" };
    let inspector = w.root.join("probe");
    fs::write(&inspector, format!("echo '{foreign}'\necho 'work dir there'\n")).unwrap();
    let cfg = fs::read_to_string(&w.config).unwrap();
    let mut lines: Vec<_> = cfg.lines().map(str::to_string).collect();
    *lines.iter_mut().find(|l| l.starts_with("ssh =")).unwrap() = format!("ssh = ['bash', '{}']", inspector.display());
    let config = lines.join("\n");
    fs::write(&w.config, &config).unwrap();
    let out = w.run(&["doctor"]);
    assert_eq!(out.status.code(), Some(1));
    let report = text(&out.stdout);
    assert!(report.contains("xtd_path") && report.contains("SSH answers"), "{report}");
    fs::write(&w.config, config.replace("[targets.box]", " [targets.box]\nxtd_path='/absent/worker'")).unwrap();
    let out = w.run(&["doctor"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).contains("can't read xtd_path"));
    assert!(!w.host.join("helpers").exists());
}

#[test]
fn failed_worker_checks_hide_slots_until_recovery_without_replaying_ssh() {
    let w = World::new("");
    let old = fs::read_to_string(&w.config).unwrap();
    let script = w.root.join("check-platform");
    let foreign = if cfg!(target_os = "linux") { "Darwin arm64" } else { "Linux aarch64" };
    let calls = w.root.join("calls");
    let answer = |reply: &str| {
        fs::write(&script, format!("echo called >> '{}'\n{reply}\n", calls.display())).unwrap();
    };
    let cfg = old
        .lines()
        .map(|s| if s.starts_with("ssh =") { format!("ssh=['bash','{}']", script.display()) } else { s.to_string() })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&w.config, &cfg).unwrap();
    let probe = || w.xt(&["targets", "--probe", "box"]).env("PATH", "/usr/bin:/bin").output().unwrap();
    let row = || {
        let out = w.run(&["targets", "--json"]);
        let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!data.to_string().contains("private-stderr"));
        data["targets"][0].clone()
    };
    assert_eq!(row()["free_slots"], serde_json::json!([]));
    assert!(row()["probe_failure"].is_null());
    assert!(!calls.exists());
    answer(&format!("echo '{foreign}'"));
    assert!(!probe().status.success());
    let failed = row();
    assert_eq!(failed["probe_failure"]["reason"], "helper_unavailable");
    assert_eq!(failed["free_slots"], serde_json::json!([]));
    assert!(failed["probe_failure"]["received"].is_u64());
    let report = text(&w.run(&["targets"]).stdout);
    assert!(report.contains("xt doctor --ssh") && report.contains("slot 1: worker availability unknown"), "{report}");
    assert_eq!(fs::read_to_string(&calls).unwrap(), "called\n");
    assert!(!w.state.join("capacity/box.json").exists());
    let checked = w.run(&["check-connection", "box", "--json"]);
    assert_eq!(checked.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(report["issue"], "worker_unavailable");
    assert!(report["hint"].as_str().unwrap().contains("xt doctor --ssh"));
    fs::write(&w.config, cfg.replace("builder@box", "builder@other")).unwrap();
    assert!(row()["probe_failure"].is_null());
    fs::write(&w.config, &cfg).unwrap();
    answer("echo private-stderr >&2; exit 255");
    assert!(!probe().status.success());
    assert_eq!(row()["probe_failure"]["reason"], "check_failed");
    let record = w.state.join("capacity/box.failure");
    let mut report: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert!(!report.to_string().contains("private-stderr"));
    report[1]["received"] = 1.into();
    fs::write(&record, serde_json::to_vec(&report).unwrap()).unwrap();
    assert_eq!(row()["free_slots"], serde_json::json!([]));
    fs::write(&w.config, old).unwrap();
    assert!(probe().status.success());
    assert!(!record.exists());
    let ok = row();
    assert!(ok["probe_failure"].is_null());
    assert_eq!(ok["free_slots"], serde_json::json!([1]));
    let cache = w.state.join("capacity/box.json");
    let mut sample: serde_json::Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
    sample["received"] = 1.into();
    fs::write(&cache, serde_json::to_vec(&sample).unwrap()).unwrap();
    let expired = row();
    assert!(expired["reading"].is_null() && expired["probe_failure"].is_null());
    assert_eq!(expired["free_slots"], serde_json::json!([]));
    assert!(expired["software"].is_object());
}

#[test]
fn ssh_preflight_uses_only_declared_workers_and_never_installs() {
    let w = World::new("");
    let mark = w.root.join("connected");
    let script = w.root.join("inspect");
    fs::write(&script, format!("echo called >> '{}'\nuname -sm\n", mark.display())).unwrap();
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let cfg = format!(
        r#"
[targets.first]
kind='ssh'
host='builder@one'
os='{os}'
arch='{arch}'
work_dir='{}'
ssh=['bash','{}']

[targets.unrelated]
kind='local'
[targets.other]
kind='ssh'
host='builder@two'
work_dir='{}'
ssh=['bash','{}']
"#,
        w.host.display(),
        script.display(),
        w.host.display(),
        script.display()
    );
    fs::write(&w.config, &cfg).unwrap();
    let offline = w.run(&["doctor", "--ssh", "--offline", "--json"]);
    assert_eq!(offline.status.code(), Some(1), "{offline:?}");
    let data: serde_json::Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(data["failed"], 1);
    let rows = data["workers"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["helper"]["evidence"], "build_record");
    assert_eq!(
        rows[0]["helper"]["sha256"],
        crosstown::helper_version(std::path::Path::new(env!("CARGO_BIN_EXE_xtd"))).unwrap()
    );
    assert!(rows[1]["error"].as_str().unwrap().contains("unknown"));
    assert!(!mark.exists() && !w.state.exists());
    let online = w.run(&["doctor", "--ssh", "--json"]);
    assert!(online.status.success(), "{online:?}");
    let data: serde_json::Value = serde_json::from_slice(&online.stdout).unwrap();
    assert_eq!(data["failed"], 0);
    assert_eq!(data["workers"][1]["helper"], rows[0]["helper"]);
    assert_eq!(fs::read_to_string(&mark).unwrap().lines().count(), 2);
    assert!(!w.host.join("helpers").exists());
}

#[test]
fn ssh_preflight_detects_explicit_wrong_platform_and_labels_older_helpers() {
    let w = World::new("");
    let old = w.root.join("older");
    let mut header = [0_u8; 64];
    header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    header[16] = 2;
    header[18] = 183;
    fs::write(&old, header).unwrap();
    let cfg = format!(
        "[targets.box]\nkind='ssh'\nhost='builder@box'\nwork_dir='{}'\nos='linux'\narch='arm64'\nxtd_path='{}'\n",
        w.host.display(),
        old.display()
    );
    fs::write(&w.config, &cfg).unwrap();
    let args = ["doctor", "--ssh", "--offline"];
    let ok = w.run(&args);
    assert!(ok.status.success() && text(&ok.stdout).contains("header_only"), "{ok:?}");
    fs::write(&w.config, cfg.replace("arm64", "x64")).unwrap();
    let bad = w.run(&args);
    assert_eq!(bad.status.code(), Some(1));
    assert!(text(&bad.stdout).contains("expected linux-x64"), "{bad:?}");
    assert!(!w.state.exists());
}

#[test]
fn a_second_slot_waits_for_the_shared_repository_to_finish_initialising() {
    let w = World::new("");
    let repo = w.host.join("app.git");
    fs::create_dir(&repo).unwrap();
    // A shell function signals the first readiness wait. This lets us
    // hold the creator between mkdir and git init without a timing race.
    let script = format!(
        "sleep() {{ touch waiting-for-repo; command sleep \"$@\"; }}\n{}",
        include_str!("../src/kind/install.sh")
    );
    let mut child = std::process::Command::new("bash")
        .args(["-c", &script, "xt-install"])
        .arg(&w.host)
        .arg(&repo)
        .args(["unused", "xtd", "check"])
        .current_dir(&w.root)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("installer waiting or returned early", || {
        w.root.join("waiting-for-repo").exists() || child.try_wait().unwrap().is_some()
    });
    assert!(child.try_wait().unwrap().is_none(), "installer accepted an incomplete repo");
    git(&w.root, &["init", "--bare", "-q", repo.to_str().unwrap()]);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"missing");
}

#[test]
fn runs_the_working_tree_and_exits_with_the_commands_code() {
    let w = World::new("");
    fs::write(w.repo.join("a.txt"), "a2\n").unwrap();
    fs::write(w.repo.join("b.txt"), "untracked\n").unwrap();
    fs::write(w.repo.join("ignored.txt"), "never sent\n").unwrap();
    let out =
        w.run(&["run", "-t", "box", "--", "cat a.txt b.txt; ls ignored.txt 2>/dev/null; echo to-stderr >&2; exit 7"]);
    assert_eq!(out.status.code(), Some(7), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "a2\nuntracked\n");
    let err = text(&out.stderr);
    assert!(err.contains("to-stderr"), "{err}");
    assert!(err.contains("with changes"), "{err}");
    // The caller's own index is untouched: b.txt is still untracked.
    assert!(git(&w.repo, &["status", "--porcelain"]).contains("?? b.txt"));
}

#[test]
fn several_arguments_are_one_argv() {
    let w = World::new("");
    let out = w.run(&["run", "-t", "box", "--", "printf", "%s|", "a b", "it's"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "a b|it's|");
}

#[test]
fn runs_in_the_callers_directory() {
    let w = World::new("");
    let out = w.xt(&["run", "-t", "box", "--", "pwd; cat s.txt"]).current_dir(w.repo.join("sub")).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.ends_with("/src/sub\ns1\n"), "{stdout}");
}

#[test]
fn runs_a_commit() {
    let w = World::new("");
    let first = git(&w.repo, &["rev-parse", "HEAD"]);
    fs::write(w.repo.join("a.txt"), "a2\n").unwrap();
    git(&w.repo, &["commit", "-qam", "two"]);
    fs::write(w.repo.join("a.txt"), "a3 uncommitted\n").unwrap();
    let out = w.run(&["run", "-t", "box", "--ref", &first, "--", "cat a.txt; echo $XT_COMMIT $XT_DIRTY"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), format!("a1\n{first} 0\n"));
}

#[test]
fn files_that_didnt_change_keep_their_times() {
    let w = World::new("");
    assert!(w.run(&["run", "-t", "box", "--", "true"]).status.success());
    let mtime = |f: &str| fs::metadata(w.src(1).join(f)).unwrap().modified().unwrap();
    let (a, c) = (mtime("a.txt"), mtime("c.txt"));
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(w.repo.join("a.txt"), "a2\n").unwrap();
    let out = w.run(&["run", "-t", "box", "--", "cat a.txt"]);
    assert_eq!(text(&out.stdout), "a2\n");
    assert!(mtime("a.txt") > a, "a changed, so it's newer");
    assert_eq!(mtime("c.txt"), c, "c didn't change, so it kept its time");
}

#[test]
fn a_file_the_last_run_left_is_cleaned_but_ignored_ones_stay() {
    let w = World::new("");
    assert!(w.run(&["run", "-t", "box", "--", "echo x > stray.txt; echo y > ignored.txt"]).status.success());
    let out = w.run(&["run", "-t", "box", "--", "ls stray.txt ignored.txt 2>&1; true"]);
    let stdout = text(&out.stdout);
    assert!(stdout.contains("No such file"), "{stdout}");
    assert!(stdout.contains("\nignored.txt") || stdout.starts_with("ignored.txt"), "{stdout}");
}

#[test]
fn passes_the_environment_it_should_and_no_more() {
    let w = World::new("");
    let cfg = fs::read_to_string(&w.config).unwrap().replace(
        "arch = \"arm64\"\n",
        "arch = \"arm64\"\npass_env = [\"APP_*\", \"!APP_SKIP\"]\nenv = { BUILD_DIR = \"{slot_dir}/target\", FROM_HOST = \"$XT_SLOT-x\" }\n",
    );
    fs::write(&w.config, cfg).unwrap();
    let out = w
        .xt(&[
            "run",
            "-t",
            "box",
            "--env",
            "EXTRA",
            "--",
            "echo \"$APP_ONE|$APP_TWO|$EXTRA|$OTHER$APP_SKIP|$BUILD_DIR|$FROM_HOST\"",
        ])
        .env("APP_ONE", "it's one")
        .env("APP_TWO", "$HOME stays literal")
        .env("APP_SKIP", "left out")
        .env("EXTRA", "e")
        .env("OTHER", "not passed")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let want = format!("it's one|$HOME stays literal|e||{}/app/s1/target|1-x\n", w.host.display());
    assert_eq!(text(&out.stdout), want);
}

#[test]
fn setup_runs_first_and_can_pass_variables_on() {
    let w = World::new("");
    // TOML literal strings: setup writes a quoted assignment, as a setup script should.
    let added = r#"arch = "arm64"
setup = '''printf 'FROM_SETUP=%q\n' "it ran in $(basename "$PWD")" >> "$XT_ENV"'''
env = { PORT = "657{slot}" }
"#;
    let cfg = fs::read_to_string(&w.config).unwrap().replace("arch = \"arm64\"\n", added);
    fs::write(&w.config, cfg).unwrap();
    let out = w
        .xt(&["run", "-t", "box", "--", "echo \"$FROM_SETUP|$PORT|${XT_ENV:-unset}\""])
        .current_dir(w.repo.join("sub"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "it ran in src|6571|unset\n");
}

#[test]
fn a_failing_setup_means_the_command_never_ran() {
    let w = World::new("");
    let cfg =
        fs::read_to_string(&w.config).unwrap().replace("arch = \"arm64\"\n", "arch = \"arm64\"\nsetup = \"exit 4\"\n");
    fs::write(&w.config, cfg).unwrap();
    let out = w.run(&["run", "-t", "box", "--", "echo never"]);
    assert_eq!(out.status.code(), Some(125));
    assert_eq!(text(&out.stdout), "");
    assert!(text(&out.stderr).contains("setup failed with exit 4"), "{}", text(&out.stderr));
}

#[test]
fn the_commands_own_255_is_its_exit_code() {
    let w = World::new("");
    let out = w.run(&["run", "-t", "box", "--", "exit 255"]);
    assert_eq!(out.status.code(), Some(255), "{}", text(&out.stderr));
}

#[test]
fn fetches_files_back() {
    let w = World::new("");
    let dest = w.root.join("got");
    let out = w.run(&[
        "run",
        "-t",
        "box",
        "--fetch",
        "out/*.xml",
        "--fetch",
        "missing.txt",
        "--out",
        dest.to_str().unwrap(),
        "--",
        "mkdir -p out && echo '<r/>' > out/junit.xml && echo n > out/note.txt",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(dest.join("out/junit.xml")).unwrap(), "<r/>\n");
    assert!(!dest.join("out/note.txt").exists());
    assert!(text(&out.stderr).contains("nothing matches missing.txt"));
}

#[test]
fn a_signal_stops_the_command_on_the_host() {
    let w = World::new("");
    let mut child = w
        .xt(&["run", "-t", "box", "--", "echo started; sleep 30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "started");
    let pgid: i32 = fs::read_to_string(w.host.join("run/1.pgid")).unwrap().trim().parse().unwrap();
    assert!(alive_group(pgid));
    unsafe_kill(child.id(), libc_sigterm());
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130));
    assert!(!alive_group(pgid), "the command's group ended");
}

#[test]
fn a_timeout_stops_the_command() {
    let w = World::new("");
    let started = Instant::now();
    let out = w.run(&["run", "-t", "box", "--timeout", "2s", "--", "sleep 30"]);
    assert_eq!(out.status.code(), Some(124), "{}", text(&out.stderr));
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_run_whose_xt_died_is_ended_by_the_next_one_in_its_slot() {
    let w = World::new("");
    let mut first = w
        .xt(&["run", "-t", "box", "--", "echo started; sleep 30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(first.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "started");
    let pgid: i32 = fs::read_to_string(w.host.join("run/1.pgid")).unwrap().trim().parse().unwrap();
    unsafe_kill(first.id(), 9);
    first.wait().unwrap();
    assert!(alive_group(pgid), "killing xt outright leaves the command running");
    let out = w.run(&["run", "-t", "box", "--", "echo second"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("lost its xt; stopping what it left"), "{}", text(&out.stderr));
    assert!(!alive_group(pgid));
    let ps = text(&w.run(&["ps", "--all"]).stdout);
    assert!(ps.lines().nth(1).is_some_and(|l| l.contains("cancelled")), "the orphan is recorded as cancelled: {ps}");
}

#[test]
fn the_host_ends_a_run_still_in_the_slot_when_this_machine_has_no_record_of_it() {
    let w = World::new("");
    let mut first = w
        .xt(&["run", "-t", "box", "--", "echo started; sleep 30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(first.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "started");
    let pgid: i32 = fs::read_to_string(w.host.join("run/1.pgid")).unwrap().trim().parse().unwrap();
    unsafe_kill(first.id(), 9);
    first.wait().unwrap();
    // As if another machine (or a lost state dir) had run it: no local note of it.
    fs::write(w.state.join("slots/box/1.lock"), "").unwrap();
    let out = w.run(&["run", "-t", "box", "--", "echo second"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("still had run"), "{}", text(&out.stderr));
    assert!(fs::read_to_string(w.host.join("run/takeovers.log")).unwrap().contains("ended by"));
    assert!(!alive_group(pgid));
}

#[test]
fn needs_and_refusals_say_why() {
    let w = World::new("");
    let out = w.run(&["run", "--need", "arch:x64", "--", "true"]);
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("box hasn't the tag arch:x64"), "{}", text(&out.stderr));
}

#[test]
fn a_run_from_another_workspace_in_the_slot_is_ended_too() {
    let w = World::new("");
    let mut first = w
        .xt(&["run", "-t", "box", "--", "echo started; sleep 30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(first.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "started");
    let pgid: i32 = fs::read_to_string(w.host.join("run/1.pgid")).unwrap().trim().parse().unwrap();
    unsafe_kill(first.id(), 9);
    first.wait().unwrap();
    fs::write(w.state.join("slots/box/1.lock"), "").unwrap();
    // Another repository, so another workspace on the host, in the same slot.
    let other = w.root.join("other");
    fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    fs::write(other.join("o.txt"), "o\n").unwrap();
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-qm", "o"]);
    let out = w.xt(&["run", "-t", "box", "--", "cat o.txt"]).current_dir(&other).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "o\n");
    assert!(!alive_group(pgid), "the other workspace's run was ended");
}

#[test]
fn a_stop_ends_a_command_that_ignores_term() {
    let w = World::new("");
    let mut child = w
        .xt(&["run", "-t", "box", "--", "trap '' TERM; echo started; sleep 30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "started");
    let pgid: i32 = fs::read_to_string(w.host.join("run/1.pgid")).unwrap().trim().parse().unwrap();
    unsafe_kill(child.id(), libc_sigterm());
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(!alive_group(pgid), "KILL followed TERM");
}

#[test]
fn a_stop_during_setup_ends_the_setup() {
    let w = World::new("");
    let marker = w.root.join("setup.pid");
    let cfg = fs::read_to_string(&w.config).unwrap().replace(
        "arch = \"arm64\"\n",
        &format!("arch = \"arm64\"\nsetup = '''echo $$ > {}; sleep 30'''\n", marker.display()),
    );
    fs::write(&w.config, cfg).unwrap();
    let mut child =
        w.xt(&["run", "-t", "box", "--", "echo never"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    wait_until("setup starts", || fs::read_to_string(&marker).is_ok_and(|s| !s.trim().is_empty()));
    let pid = fs::read_to_string(&marker).unwrap().trim().to_string();
    unsafe_kill(child.id(), libc_sigterm());
    assert_eq!(child.wait().unwrap().code(), Some(130));
    wait_until("setup's process ends", || {
        !std::process::Command::new("kill").arg("-0").arg(&pid).stderr(Stdio::null()).status().unwrap().success()
    });
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut out).unwrap();
    assert_eq!(out, "", "the command never ran");
}

#[test]
fn the_hosts_env_files_are_private_and_gone_after() {
    let w = World::new("");
    let mode = w.root.join("mode");
    let cfg = fs::read_to_string(&w.config).unwrap().replace(
        "arch = \"arm64\"\n",
        &format!("arch = \"arm64\"\nsetup = '''ls -l \"$XT_ENV\" | cut -c1-10 > {}'''\n", mode.display()),
    );
    fs::write(&w.config, cfg).unwrap();
    let out = w.run(&["run", "-t", "box", "--", "true"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(&mode).unwrap(), "-rw-------\n", "setup's env file is private");
    let left: Vec<String> =
        walk(&w.host).into_iter().filter(|p| p.ends_with(".env") || p.contains("setup-env")).collect();
    assert!(left.is_empty(), "no env file is left on the host: {left:?}");
}

#[test]
fn fetches_names_that_look_like_options_or_have_spaces() {
    let w = World::new("");
    let dest = w.root.join("got");
    let out = w.run(&[
        "run",
        "-t",
        "box",
        "--fetch",
        "out/*",
        "--out",
        dest.to_str().unwrap(),
        "--",
        "mkdir -p out && echo d > out/-dash.txt && echo s > 'out/with space.txt'",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(dest.join("out/-dash.txt")).unwrap(), "d\n");
    assert_eq!(fs::read_to_string(dest.join("out/with space.txt")).unwrap(), "s\n");
}

#[test]
fn a_fetch_outside_the_tree_is_refused() {
    let w = World::new("");
    for bad in ["../x", "/etc/hosts", "a/../../x"] {
        let out = w.run(&["run", "-t", "box", "--fetch", bad, "--", "true"]);
        assert_eq!(out.status.code(), Some(125), "{bad}");
        assert!(text(&out.stderr).contains("without .."), "{}", text(&out.stderr));
    }
}

/// Every file under `dir`, skipping checkouts.
fn walk(dir: &std::path::Path) -> Vec<String> {
    let mut found = vec![];
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() && !p.is_symlink() {
            if p.file_name().is_some_and(|n| n == "src" || n == ".git") {
                continue;
            }
            found.extend(walk(&p));
        } else {
            found.push(p.to_string_lossy().into_owned());
        }
    }
    found
}

fn libc_sigterm() -> i32 {
    15
}

fn unsafe_kill(pid: u32, sig: i32) {
    std::process::Command::new("kill").arg(format!("-{sig}")).arg(pid.to_string()).status().unwrap();
}

#[test]
fn failed_cleanup_preserves_the_old_slot_and_refuses_the_next_command() {
    let w = World::new("");
    let mut first = w
        .xt(&["run", "-t", "box", "--", "echo ready; sleep 45"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(first.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "ready");
    first.kill().unwrap();
    first.wait().unwrap();
    let slot = w.state.join("slots/box/1.lock");
    let note = fs::read_to_string(&slot).unwrap();
    let id = note.split_whitespace().nth(1).unwrap();
    let original = fs::read_to_string(&w.config).unwrap();
    let broken = original.replace(&format!("{}/tests/fake-ssh", env!("CARGO_MANIFEST_DIR")), "/usr/bin/false");
    assert_ne!(broken, original);
    fs::write(&w.config, broken).unwrap();
    let blocked = w.run(&["run", "-t", "box", "--", "echo never"]);
    assert_eq!(blocked.status.code(), Some(125), "{}", text(&blocked.stderr));
    assert!(text(&blocked.stderr).contains("couldn't stop run"), "{}", text(&blocked.stderr));
    assert!(blocked.stdout.is_empty());
    assert_eq!(fs::read_to_string(&slot).unwrap(), note);
    let ps = text(&w.run(&["ps", "--all"]).stdout);
    assert!(ps.lines().any(|l| l.contains(id) && l.contains("orphaned")), "{ps}");
    assert!(ps.lines().any(|l| l.contains("never") && l.contains("failed")), "{ps}");
    fs::write(&w.config, original).unwrap();
    let retry = w.run(&["run", "-t", "box", "--", "echo recovered"]);
    assert_eq!(retry.status.code(), Some(0), "{}", text(&retry.stderr));
    assert_eq!(text(&retry.stdout), "recovered\n");
    let ps = text(&w.run(&["ps", "--all"]).stdout);
    assert!(ps.lines().any(|l| l.contains(id) && l.contains("cancelled")), "{ps}");
}

#[test]
fn xtd_is_immutable_and_returns_a_receipt_from_the_supervisor() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let w = World::new("");
    let original = w.host.join("xt-run.sh");
    fs::write(&original, "old clients still need this").unwrap();
    let run = || w.run(&["run", "-t", "box", "--", "echo ran; exit 7"]);
    let first = run();
    assert_eq!(first.status.code(), Some(7), "{}", text(&first.stderr));
    let dir = fs::read_dir(w.state.join("runs")).unwrap().next().unwrap().unwrap().path();
    let record: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("remote.json")).unwrap()).unwrap();
    assert_eq!(record["native"], true);
    assert_eq!(record["phase"], "Discharged");
    let hash = record["helper"].as_str().unwrap();
    let path = w.host.join(format!("helpers/{hash}.xtd"));
    let info = fs::metadata(&path).unwrap();
    assert_eq!(info.mode() & 0o777, 0o500);
    let usage: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("usage.json")).unwrap()).unwrap();
    assert_eq!(usage["run"], dir.file_name().unwrap().to_str().unwrap());
    assert_eq!(usage["exit"], 7);
    assert!(usage["cpu_us"].as_u64().unwrap() > 0, "{usage}");
    assert!(usage["peak_bytes"].as_u64().unwrap() > 0, "{usage}");
    assert_eq!(run().status.code(), Some(7));
    assert_eq!(fs::metadata(&path).unwrap().ino(), info.ino());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&path, "bad contents").unwrap();
    let refused = run();
    assert_eq!(refused.status.code(), Some(125), "{}", text(&refused.stderr));
    assert!(text(&refused.stderr).contains("checksum mismatch"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "bad contents");
    assert_eq!(fs::read_to_string(&original).unwrap(), "old clients still need this");
}

#[test]
fn xtd_wont_signal_a_group_based_on_a_stale_slot_note() {
    use std::os::unix::process::CommandExt;
    let w = World::new("");
    let mut other = std::process::Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
    let dir = w.host.join("run");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("1.run"), "old-run").unwrap();
    fs::write(dir.join("1.pgid"), other.id().to_string()).unwrap();
    let outcome = w.run(&["run", "-t", "box", "--", "echo never"]);
    let alive = other.try_wait().unwrap().is_none();
    let _ = other.kill();
    other.wait().unwrap();
    assert!(alive);
    assert!(outcome.stdout.is_empty());
    assert_eq!(outcome.status.code(), Some(125));
    assert!(text(&outcome.stderr).contains("without its supervisor"), "{}", text(&outcome.stderr));
}

#[test]
fn machine_probes_read_live_slot_locks_without_disturbing_the_owner() {
    let w = World::new("");
    for name in ["here", "box"] {
        let probe = || {
            let result = w.run(&["targets", "--probe", name]);
            assert!(result.status.success(), "{}", text(&result.stderr));
            let reading: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
            assert!(reading["cpus"].as_u64().unwrap() > 0);
            assert!(reading["free_disk_bytes"].as_u64().unwrap() > 0);
            assert!(reading["free_memory_bytes"].is_u64(), "{reading}");
            assert!(reading["load_one"].is_number(), "{reading}");
            reading["slots"][0].clone()
        };
        assert_eq!(probe()["busy"], false);
        let mut first = w
            .xt(&["run", "-t", name, "--", "echo started; sleep 45"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(first.stdout.take().unwrap()).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "started");
        let slot = probe();
        assert_eq!(slot["busy"], true);
        assert_eq!(slot["workspace"], "app");
        if name == "box" {
            let observer = |args: &[&str]| {
                w.xt(args).env("XT_STATE_DIR", w.root.join("observer")).env("PATH", "/usr/bin:/bin").output().unwrap()
            };
            assert!(observer(&["targets", "--probe", "box"]).status.success());
            let report: serde_json::Value = serde_json::from_slice(&observer(&["targets", "--json"]).stdout).unwrap();
            assert_eq!(report["targets"][0]["free_slots"], serde_json::json!([]));
            assert!(text(&observer(&["targets"]).stdout).contains("busy on worker"));
            let other = w
                .xt(&["run", "-t", name, "--timeout", "2s", "--", "echo never"])
                .env("XT_STATE_DIR", w.root.join("other-state"))
                .output()
                .unwrap();
            assert!(other.stdout.is_empty(), "{}", text(&other.stdout));
            assert!(first.try_wait().unwrap().is_none());
            assert!(!w.host.join("run/takeovers.log").exists());
        }
        unsafe_kill(first.id(), libc_sigterm());
        assert_eq!(first.wait().unwrap().code(), Some(130));
        assert_eq!(probe()["busy"], false);
    }
}

#[test]
fn job_returns_summary_and_only_requested_artifacts() {
    let w = World::new("");
    common::conformance::machine_results(&w, "box", "ssh");
}

#[test]
fn connector_contract() {
    let w = World::new("");
    common::conformance::check(&w, "box", "host", "own", |args| {
        let mut c = w.xt(&["run", "-t", "box"]);
        c.args(args);
        c
    });
}

#[test]
fn declared_ssh_platform_is_checked_before_upload_and_binds_cached_capacity() {
    let w = World::new("");
    let original = fs::read_to_string(&w.config).unwrap();
    let os = std::env::consts::OS;
    let other = if os == "linux" { "macos" } else { "linux" };
    let config = |o: &str, arch: &str| original.replace("arch = \"arm64\"", &format!("os='{o}'\narch='{arch}'"));
    let cpu = std::env::consts::ARCH;
    let other_cpu = if cpu == "aarch64" { "x64" } else { "arm64" };
    let mismatch = config(other, cpu);
    let explicit =
        mismatch.replace("[targets.box]", &format!("[targets.box]\nxtd_path='{}'", env!("CARGO_BIN_EXE_xtd")));
    for cfg in [&mismatch, &explicit, &config(os, other_cpu)] {
        fs::write(&w.config, cfg).unwrap();
        let preflight = w.run(&["doctor", "--ssh", "--json"]);
        assert_eq!(preflight.status.code(), Some(1));
        assert!(text(&preflight.stdout).contains("saved worker platform"));
        let check = w.run(&["check-connection", "box", "--json"]);
        assert_eq!(check.status.code(), Some(1));
        let receipt: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
        assert_eq!(receipt["issue"], "worker_platform_mismatch");
        let run = w.run(&["run", "-t", "box", "--", "touch should-not-run"]);
        assert!(!run.status.success());
        assert_eq!(fs::read_dir(&w.host).unwrap().count(), 0);
    }
    fs::write(&w.config, config(os, cpu)).unwrap();
    let check = w.run(&["check-connection", "box", "--json"]);
    assert!(check.status.success(), "{check:?}");
    let row = || {
        let out = w.run(&["targets", "--json"]);
        let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        data["targets"][0].clone()
    };
    assert!(row()["reading"].is_object());
    fs::write(&w.config, &mismatch).unwrap();
    assert!(row()["reading"].is_null());
    assert!(row()["software"].is_null());
}
