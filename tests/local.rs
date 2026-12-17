mod common;

use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Command, Stdio},
};

use common::{World, alive_group, git, text, wait_until};

fn with_setup(setup: &str) -> World {
    let w = World::new("");
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("kind = \"local\"\n", &format!("kind = \"local\"\nsetup = '''{setup}'''\n"));
    fs::write(&w.config, cfg).unwrap();
    w
}

fn alive(pid: &str) -> bool {
    Command::new("kill").arg("-0").arg(pid).stderr(Stdio::null()).status().unwrap().success()
}

/// Every file under the state's runs directory, by name.
fn run_files(w: &World) -> Vec<String> {
    fs::read_dir(w.state.join("runs"))
        .unwrap()
        .flatten()
        .flat_map(|d| fs::read_dir(d.path()).unwrap().flatten())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn a_stalled_git_probe_cannot_run_past_the_timeout() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new("");
    let probe = w.root.join("git");
    fs::write(&probe, "#!/bin/sh\nexec sleep 20\n").unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
    let start = std::time::Instant::now();
    let result = w
        .xt(&["run", "-t", "here", "--timeout", "1s", "--", "echo never"])
        .env("PATH", format!("{}:/bin:/usr/bin", w.root.display()))
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(124), "{}", text(&result.stderr));
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    assert!(result.stdout.is_empty());
}

#[test]
fn runs_in_place_with_the_commands_exit_code() {
    let w = World::new("");
    fs::write(w.repo.join("a.txt"), "edited here\n").unwrap();
    let out = w.run(&["run", "-t", "here", "--", "cat a.txt; echo $XT_TARGET $XT_SLOT; exit 3"]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "edited here\nhere 1\n");
}

#[test]
fn refuses_a_ref_it_cant_run_in_place() {
    let w = World::new("");
    let first = git(&w.repo, &["rev-parse", "HEAD"]);
    fs::write(w.repo.join("a.txt"), "a2\n").unwrap();
    git(&w.repo, &["commit", "-qam", "two"]);
    let out = w.run(&["run", "-t", "here", "--ref", &first, "--", "true"]);
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("only at a clean HEAD"), "{}", text(&out.stderr));
    let head = git(&w.repo, &["rev-parse", "HEAD"]);
    assert_eq!(w.run(&["run", "-t", "here", "--ref", &head, "--", "true"]).status.code(), Some(0));
}

#[test]
fn logs_and_ps_show_a_finished_run() {
    let w = World::new("");
    let out = w.run(&["run", "-t", "here", "--", "echo out; echo err >&2"]);
    assert!(out.status.success());
    let ps = text(&w.run(&["ps", "--all"]).stdout);
    let id = ps.lines().nth(1).and_then(|l| l.split_whitespace().next()).unwrap().to_string();
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(w.state.join("runs").join(&id)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let bytes = fs::read(w.state.join("runs").join(&id).join("usage.json")).unwrap();
    let usage: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(usage["run"], id);
    assert_eq!(usage["exit"], 0);
    assert!(usage["peak_bytes"].as_u64().unwrap() > 0);
    assert!(usage["cpu_us"].as_u64().unwrap() > 0);
    assert!(ps.contains("exit 0"), "{ps}");
    let log = text(&w.run(&["logs", &id[..10]]).stdout);
    assert!(log.contains("out\n") && log.contains("err\n"), "{log}");
}

#[test]
fn setup_runs_in_the_trees_root_and_passes_variables_on() {
    let w = with_setup(
        r#"printf 'FROM_SETUP=%q\n' "ran in $(basename "$PWD")" >> "$XT_ENV"; ls -l "$XT_ENV" | cut -c1-10 > mode"#,
    );
    let out = w
        .xt(&["run", "-t", "here", "--", "echo \"$FROM_SETUP|${XT_ENV:-unset}|$(basename \"$PWD\")\""])
        .current_dir(w.repo.join("sub"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "ran in app|unset|sub\n");
    assert_eq!(fs::read_to_string(w.repo.join("mode")).unwrap(), "-rw-------\n", "setup's env file is private");
    let left: Vec<String> = run_files(&w).into_iter().filter(|n| n == "env" || n == "setup-env").collect();
    assert!(left.is_empty(), "no environment file is left behind: {left:?}");
}

#[test]
fn a_failing_local_setup_means_the_command_never_ran() {
    let w = with_setup("echo half >> \"$XT_ENV\"; exit 4");
    let out = w.run(&["run", "-t", "here", "--", "echo never"]);
    assert_eq!(out.status.code(), Some(125));
    assert_eq!(text(&out.stdout), "");
    assert!(text(&out.stderr).contains("setup failed with exit 4"), "{}", text(&out.stderr));
    assert!(!run_files(&w).iter().any(|n| n == "setup-env"), "the half-written env file is gone");
}

#[test]
fn what_ignores_term_is_killed_when_the_command_ends() {
    let w = World::new("");
    let out = w.run(&["run", "-t", "here", "--", "trap '' TERM; sleep 60 >/dev/null 2>&1 & echo $!"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let pid = text(&out.stdout).trim().to_string();
    assert!(!alive(&pid), "the left-behind sleep {pid} was ended");
}

#[test]
fn local_supervisor_stops_the_group_when_xt_dies_even_without_another_run() {
    let w = World::new("");
    let mut first = w
        .xt(&["run", "-t", "here", "--", "echo started; sleep 30"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(first.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "started");
    let remote = fs::read_dir(w.state.join("runs"))
        .unwrap()
        .flatten()
        .map(|d| d.path().join("remote.json"))
        .find(|p| p.exists())
        .expect("the run recorded its group");
    let recorded: serde_json::Value = serde_json::from_str(&fs::read_to_string(remote).unwrap()).unwrap();
    let pgid = recorded["pgid"].as_i64().unwrap() as i32;
    assert!(alive_group(pgid));
    first.kill().unwrap();
    first.wait().unwrap();
    wait_until("the supervisor stops the orphan before another request", || !alive_group(pgid));
    let out = w.run(&["run", "-t", "here", "--", "echo second"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "second\n");
    assert!(text(&out.stderr).contains("lost its xt"), "{}", text(&out.stderr));
    assert!(text(&w.run(&["ps", "--all"]).stdout).contains("cancelled"));
}

#[test]
fn stale_group_number_never_authorizes_a_signal() {
    use std::os::unix::process::CommandExt;
    let w = World::new("");
    let out = w.run(&["run", "-t", "here", "--", "echo $XT_RUN"]);
    assert!(out.status.success());
    let id = text(&out.stdout).trim().to_string();
    let dir = w.state.join("runs").join(&id);
    let mut meta: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
    meta["state"] = "running".into();
    meta["ended"] = serde_json::Value::Null;
    meta["exit"] = serde_json::Value::Null;
    meta["created"] = 1.into(); // stale orphans must survive pruning
    fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
    let mut other = Command::new("sleep").arg("60").process_group(0).spawn().unwrap();
    // A pre-upgrade record whose group number now belongs to someone else.
    fs::write(dir.join("remote.json"), serde_json::json!({"pgid": other.id()}).to_string()).unwrap();
    let slot = w.state.join("slots/here/1.lock");
    let note = format!("123 {id} 1\n");
    fs::write(&slot, &note).unwrap();
    let cancel = w.run(&["cancel", &id]);
    let still_running = other.try_wait().unwrap().is_none();
    let record = fs::read_to_string(dir.join("remote.json")).unwrap();
    let left = w.run(&["left", "here"]);
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(still_running, "a stale group id is never a reason to stop an unrelated process");
    assert_eq!(cancel.status.code(), Some(125), "{}", text(&cancel.stderr));
    assert!(record.contains("unresolved"), "{record}");
    assert_eq!(left.status.code(), Some(1), "{}", text(&left.stdout));
    assert_eq!(fs::read_to_string(&slot).unwrap(), note);
    let retry = w.run(&["run", "-t", "here", "--", "echo safe"]);
    assert_eq!(retry.status.code(), Some(0), "{}", text(&retry.stderr));
    assert_eq!(text(&retry.stdout), "safe\n");
    assert!(fs::read_to_string(dir.join("remote.json")).unwrap().contains("discharged"));
}

#[test]
fn failed_intent_write_prevents_setup_and_execution() {
    let w = with_setup("touch setup-started");
    assert!(w.run(&["hold", "here"]).status.success());
    let child = w.xt(&["run", "-t", "here", "--", "touch command-started"]).stderr(Stdio::piped()).spawn().unwrap();
    w.wait_for_runs("queued", 1);
    let dir = fs::read_dir(w.state.join("runs")).unwrap().next().unwrap().unwrap().path();
    fs::create_dir(dir.join(format!("remote.tmp{}", child.id()))).unwrap();
    assert!(w.run(&["release", "here"]).status.success());
    let failed = child.wait_with_output().unwrap();
    assert_eq!(failed.status.code(), Some(125), "{}", text(&failed.stderr));
    assert!(text(&failed.stderr).contains("can't record the local process"));
    assert!(!w.repo.join("setup-started").exists() && !w.repo.join("command-started").exists());
    assert!(text(&w.run(&["ps", "--all"]).stdout).contains("failed"));
    assert!(w.run(&["run", "-t", "here", "--", "true"]).status.success());
}

#[test]
fn cancelling_and_timing_out_a_local_run_clean_up_before_returning() {
    let w = World::new("");
    let mut child = w
        .xt(&["run", "-t", "here", "--", "echo $XT_RUN $$; exec sleep 60"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ready = BufReader::new(child.stdout.take().unwrap()).lines().next().unwrap().unwrap();
    let (id, group) = ready.split_once(' ').unwrap();
    let cancel = w.run(&["cancel", id]);
    assert!(cancel.status.success(), "{}", text(&cancel.stderr));
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(!alive_group(group.parse().unwrap()));
    let timeout = w.run(&["run", "-t", "here", "--timeout", "1s", "--", "echo $$; exec sleep 60"]);
    assert_eq!(timeout.status.code(), Some(124), "{}", text(&timeout.stderr));
    assert!(!alive_group(text(&timeout.stdout).trim().parse().unwrap()));
    assert_eq!(w.run(&["left", "here"]).status.code(), Some(0));
}

/// Run separately so the regular suite also fits small CI runners.
#[test]
#[ignore = "starts 36 concurrent xt clients"]
fn burst_of_36_clients_shares_three_slots() {
    let w = World::new("");
    fs::write(&w.config, "").unwrap();
    let setup = w.run(&["connect", "local", "--name", "here", "--set", "slots=3", "--set", "placement=automatic"]);
    assert!(setup.status.success(), "{}", text(&setup.stderr));
    assert!(w.run(&["hold", "here"]).status.success());
    let mut clients: Vec<_> = (0..36)
        .map(|i| {
            // A duplicate run or a concurrent slot user makes mkdir fail.
            let command = format!(
                r#"set -e
mkdir "busy-$XT_SLOT"
trap 'rmdir "busy-$XT_SLOT"' EXIT
mkdir job-{i}
echo {i}-$XT_SLOT
exit {}"#,
                i % 5
            );
            let args = if i % 2 == 0 { vec!["run", "--", &command] } else { vec!["run", "-t", "here", "--", &command] };
            w.xt(&args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
        })
        .collect();
    wait_until("all clients have tickets", || {
        for (i, child) in clients.iter_mut().enumerate() {
            if let Some(status) = child.try_wait().unwrap() {
                let mut message = String::new();
                std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut message).unwrap();
                panic!("client {i} exited before release with {status}: {message}");
            }
        }
        fs::read_dir(w.state.join("queue"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .count()
            == 36
    });
    assert!(w.run(&["release", "here"]).status.success());
    let mut slots = std::collections::BTreeSet::new();
    for (i, child) in clients.into_iter().enumerate() {
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some((i % 5) as i32), "{}", text(&out.stderr));
        let stdout = text(&out.stdout);
        let (index, slot) = stdout.trim().split_once('-').unwrap();
        assert_eq!(index, i.to_string());
        slots.insert(slot.to_owned());
    }
    assert_eq!(slots, ["1", "2", "3"].map(String::from).into());
    assert_eq!(fs::read_dir(w.state.join("queue")).unwrap().count(), 0);
    let runs: Vec<_> = fs::read_dir(w.state.join("runs")).unwrap().flatten().collect();
    assert_eq!(runs.len(), 36);
    for run in runs {
        let record = fs::read_to_string(run.path().join("remote.json")).unwrap();
        assert!(record.contains("discharged"), "{record}");
    }
}

#[test]
fn job_returns_summary_and_only_requested_artifacts() {
    let w = World::new("");
    common::conformance::machine_results(&w, "here", "local");
}

#[test]
fn connector_contract() {
    let w = World::new("");
    common::conformance::check(&w, "here", "host", "own", |args| {
        let mut c = w.xt(&["run", "-t", "here"]);
        c.args(args);
        c
    });
}

/// Run in a writable, delegated cgroup v2 subtree with util-linux installed.
/// The descendant starts a new session, so process-group cleanup alone
/// cannot satisfy this check.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Linux cgroup v2 delegation and setsid"]
fn delegated_cgroup_removes_a_new_session_and_confirms_it_is_empty() {
    let w = World::new("");
    let script = r#"
        set -eu
        setsid sh -c 'echo $$ > descendant; exec sleep 60' </dev/null >/dev/null 2>&1 &
        for n in $(seq 100); do test ! -s descendant || break; sleep .02; done
        test -s descendant
        echo "$XT_RUN"
    "#;
    let out = w.run(&["run", "-t", "here", "--timeout", "10s", "--", script]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let dir = w.state.join("runs").join(text(&out.stdout).trim());
    let usage: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("usage.json")).unwrap()).unwrap();
    assert_eq!(usage["containment"], "cgroup_v2", "host needs a delegated subtree");
    assert!(!dir.join("cgroup").exists());
    let pid = fs::read_to_string(w.repo.join("descendant")).unwrap();
    let stat = format!("/proc/{}/stat", pid.trim());
    wait_until("descendant stopped", || match fs::read_to_string(&stat) {
        Ok(data) => data.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with("Z ")),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    });
}
