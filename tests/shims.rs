mod common;

use common::{World, text, wait_until};
use std::{
    ffi::OsString,
    fs,
    io::Write,
    os::unix::{ffi::OsStringExt, fs::PermissionsExt},
    process::{Command, Stdio},
};

fn install(script: &str) -> World {
    let w = World::new("[intercept]\ntools = ['just']");
    let real = w.root.join("real");
    fs::create_dir(&real).unwrap();
    for tool in ["cargo", "just", "npm"] {
        let path = real.join(tool);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    for _ in 0..2 {
        let out = w.run(&["setup", "shims"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(text(&out.stdout).starts_with("export PATH="));
    }
    w
}

fn tool(w: &World, name: &str) -> Command {
    let mut c = Command::new(w.state.join("shims").join(name));
    let dir = w.state.join("shims");
    c.current_dir(&w.repo)
        .env("XT_CONFIG", &w.config)
        .env("XT_STATE_DIR", &w.state)
        .env_remove("XT_RUN")
        .env("PATH", format!("{0}:{0}:{1}/real:/bin:/usr/bin", dir.display(), w.root.display()))
        .env("TRACE", w.root.join("trace"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

#[test]
fn shim_status_distinguishes_the_switch_from_path_order_without_running_tools() {
    let w = install("echo executed > should-not-execute; exit 1");
    let shims = w.state.join("shims");
    let real = w.root.join("real");
    let check = |paths: &[&std::path::Path], action: &str| {
        let out =
            w.xt(&["shims", action, "--json"]).env("PATH", std::env::join_paths(paths).unwrap()).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let absent = check(&[&real], "status");
    assert_eq!(absent["enabled"], true);
    assert_eq!(absent["save_output"], false);
    assert_eq!(absent["path"]["on_path"], false);
    let shadowed = check(&[&real, &shims], "status");
    assert_eq!(shadowed["path"]["shadowed"], serde_json::json!(["cargo", "just", "npm"]));
    let disabled = check(&[&shims, &real], "off");
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["path"]["first"], serde_json::json!(["cargo", "just", "npm"]));
    assert!(disabled["path"]["missing_tool"].as_array().unwrap().contains(&serde_json::json!("pytest")));
    let enabled = check(&[&shims, &shims, &real], "on");
    assert_eq!(enabled["enabled"], true);
    assert_eq!(enabled["path"], disabled["path"]);
    assert!(!w.repo.join("should-not-execute").exists());
    assert_eq!(fs::read_dir(w.state.join("runs")).unwrap().count(), 0);
}

#[test]
fn preserves_streams_raw_argv_environment_and_exit_without_shell_expansion() {
    let w = install(
        r#"
        printf '%s\n' "$PWD" "$EXAMPLE" "$PATH" "$@"
        cat
        echo real-error >&2
        exit 23
    "#,
    );
    let raw = OsString::from_vec(vec![b'z', 0xff]);
    let mut child = tool(&w, "cargo")
        .args(["test", "a b", "$(touch surprise)", "", "--", "--foo"])
        .arg(raw)
        .env("EXAMPLE", "a b")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"input\0bytes").unwrap();
    let out = child.wait_with_output().unwrap();
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(23), "{err}");
    let mut expected = format!(
        "{}\na b\n{}/real:/bin:/usr/bin\ntest\na b\n$(touch surprise)\n\n--\n--foo\n",
        w.repo.display(),
        w.root.display()
    )
    .into_bytes();
    expected.extend_from_slice(b"z\xff\ninput\0bytes");
    assert_eq!(out.stdout, expected, "{err}");
    assert_eq!(err.lines().count(), 2, "{err}");
    assert!(err.starts_with("xt: running on here") && err.ends_with("real-error\n"));
    assert!(!w.repo.join("surprise").exists());
    let ps = text(&w.run(&["ps", "--all"]).stdout);
    assert!(ps.contains("exit 23") && !ps.contains("surprise"), "{ps}");
    let id = ps.lines().nth(1).unwrap().split_whitespace().next().unwrap();
    assert!(w.state.join("runs").join(id).join("usage.json").is_file());
}

#[test]
fn pass_through_switch_and_an_unavailable_config_never_duplicate_a_command() {
    let w = install("echo called >> \"$TRACE\"; exit 17");
    let out = tool(&w, "npm").arg("ci").output().unwrap();
    assert_eq!(out.status.code(), Some(17));
    assert!(out.stderr.is_empty());
    assert!(w.run(&["shims", "off"]).status.success());
    let out = tool(&w, "cargo").arg("test").output().unwrap();
    assert_eq!(out.status.code(), Some(17));
    assert!(out.stderr.is_empty());
    assert!(w.run(&["shims", "on"]).status.success());
    let out = tool(&w, "just").arg("test").output().unwrap();
    assert_eq!(out.status.code(), Some(17), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("running on here"));
    fs::remove_file(&w.config).unwrap();
    let out = tool(&w, "cargo").arg("test").output().unwrap();
    assert_eq!(out.status.code(), Some(17));
    assert!(text(&out.stderr).contains("running ungated here"));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\n".repeat(4));
    assert_eq!(fs::read_dir(w.state.join("runs")).unwrap().count(), 1);
}

#[test]
fn nested_builds_share_the_outer_slot_and_status_125_is_final() {
    let w = install(r#"echo "$1" >> "$TRACE"; if test "$1" = test; then cargo build; fi; exit 125"#);
    let out = tool(&w, "cargo").arg("test").output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "test\nbuild\n");
    assert_eq!(fs::read_dir(w.state.join("runs")).unwrap().count(), 1);
}

#[test]
fn shares_the_queue_with_xt_run_and_can_be_cancelled_without_starting() {
    let w = install("echo called >> \"$TRACE\"");
    let gate = w.root.join("gate");
    fs::write(&gate, "").unwrap();
    let mut holder = w
        .xt(&["run", "-t", "here", "--", "while test -f \"$GATE\"; do sleep .1; done"])
        .env("GATE", &gate)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    w.wait_for_runs("running", 1);
    let child = tool(&w, "cargo").arg("test").spawn().unwrap();
    w.wait_for_runs("queued", 1);
    let ps = text(&w.run(&["ps"]).stdout);
    let id = ps.lines().find(|s| s.contains("queued")).unwrap().split_whitespace().next().unwrap();
    assert!(w.run(&["cancel", id]).status.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out.stderr));
    assert!(!w.root.join("trace").exists());
    fs::remove_file(gate).unwrap();
    assert!(holder.wait().unwrap().success());
}

#[test]
fn killing_a_shim_stops_its_active_tool() {
    let w = install("echo $$ > \"$TRACE\"; exec sleep 30");
    let mut child = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("tool running", || w.root.join("trace").exists());
    let group: i32 = fs::read_to_string(w.root.join("trace")).unwrap().trim().parse().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    wait_until("supervisor stopped tool", || !common::alive_group(group));
}

#[test]
#[ignore = "starts 36 simultaneous tool invocations"]
fn burst_of_36_shims_keeps_every_call_and_gives_the_person_the_first_slot() {
    let w = install(
        r#"
        set -eu
        mkdir "call-$CALLER"
        echo "$CALLER" >> "$TRACE"
        sleep 0.1
        echo "$CALLER"
        exit "$CODE"
    "#,
    );
    let cfg = fs::read_to_string(&w.config).unwrap().replace("slots = 1\nauto", "slots = {test = 3}\nauto");
    fs::write(&w.config, cfg).unwrap();
    assert!(w.run(&["hold", "here"]).status.success());
    let start = |i: usize| {
        let mut c = tool(&w, "cargo");
        c.arg("test").env("CALLER", i.to_string()).env("CODE", (i % 5).to_string());
        for k in [
            "XT_KEY",
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CODEX_THREAD_ID",
            "CURSOR_AGENT",
            "GEMINI_CLI",
            "AMP_CURRENT_THREAD_ID",
            "AGENT_THREAD_ID",
        ] {
            c.env_remove(k);
        }
        if i < 35 {
            let marker = ["CLAUDECODE", "AMP_CURRENT_THREAD_ID", "AGENT_THREAD_ID"][i % 3];
            c.env(marker, "T-1");
        }
        c.spawn().unwrap()
    };
    let mut jobs: Vec<_> = (0..35).map(start).collect();
    let count = || {
        fs::read_dir(w.state.join("queue"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|v| v == "json"))
            .count()
    };
    wait_until("35 queued agents", || count() == 35);
    jobs.push(start(35));
    wait_until("person last in line", || count() == 36);
    assert!(w.run(&["release", "here"]).status.success());
    for (i, child) in jobs.into_iter().enumerate() {
        let result = child.wait_with_output().unwrap();
        assert_eq!(result.status.code(), Some((i % 5) as i32), "{}", text(&result.stderr));
        assert_eq!(text(&result.stdout), format!("{i}\n"));
    }
    let trace = fs::read_to_string(w.root.join("trace")).unwrap();
    assert_eq!(trace.lines().next(), Some("35"));
    assert_eq!(trace.lines().count(), 36);
    assert_eq!(count(), 0);
    assert_eq!(fs::read_dir(w.state.join("runs")).unwrap().count(), 36);
}

fn daemon(w: &World, action: &str) -> serde_json::Value {
    let out = w.run(&["daemon", action, "--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn foreground(w: &World, idle: u64) -> std::process::Child {
    let child = Command::new(env!("CARGO_BIN_EXE_xtd"))
        .args(["serve", "--idle-seconds", &idle.to_string()])
        .env("XT_CONFIG", &w.config)
        .env("XT_STATE_DIR", &w.state)
        .current_dir(&w.repo)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("foreground daemon", || daemon(w, "status")["pid"] == child.id());
    child
}

#[test]
fn starts_on_demand_and_is_shared_by_subsequent_shells() {
    let w = install("echo ok");
    assert_eq!(daemon(&w, "status")["type"], "stopped");
    assert!(tool(&w, "cargo").arg("--version").status().unwrap().success());
    assert_eq!(daemon(&w, "status")["type"], "stopped");
    for verb in ["test", "check"] {
        let out = tool(&w, "cargo").arg(verb).output().unwrap();
        assert!(out.status.success() && text(&out.stderr).contains("running on here"), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "ok\n");
        let status = daemon(&w, "status");
        assert_eq!(status["idle_seconds"], 1800);
        assert_eq!(daemon(&w, "start")["pid"], status["pid"]);
    }
    assert_eq!(daemon(&w, "stop")["type"], "stopped");
    wait_until("daemon exited", || daemon(&w, "status")["type"] == "stopped");
}

#[test]
fn idle_shutdown_waits_for_clients_and_status_does_not_extend_it() {
    let w = install("echo called >> \"$TRACE\"; sleep 2");
    let mut server = foreground(&w, 1);
    let child = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("gated run", || w.root.join("trace").exists());
    let stop = w.run(&["daemon", "stop"]);
    assert!(!stop.status.success());
    assert!(text(&stop.stderr).contains("clients"));
    assert!(child.wait_with_output().unwrap().status.success());
    assert!(server.try_wait().unwrap().is_none());
    wait_until("daemon idle shutdown", || {
        let _ = w.run(&["daemon", "status"]);
        server.try_wait().unwrap().is_some()
    });
    assert!(server.wait().unwrap().success());
    assert_eq!(daemon(&w, "status")["type"], "stopped");
}

#[test]
fn losing_the_daemon_after_submission_fails_the_waiter_once_without_launching() {
    let w = install("echo called >> \"$TRACE\"");
    let mut server = foreground(&w, 30);
    assert!(w.run(&["hold", "here"]).status.success());
    let child = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("daemon waiting", || daemon(&w, "status")["waiting"] == 1);
    server.kill().unwrap();
    server.wait().unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(!w.root.join("trace").exists());
    assert_eq!(fs::read_dir(w.state.join("queue")).unwrap().count(), 0);
    assert!(w.run(&["release", "here"]).status.success());
    // A subsequent request can reclaim the stale socket and gate normally.
    let next = tool(&w, "cargo").arg("test").output().unwrap();
    assert!(next.status.success() && text(&next.stderr).contains("running on here"));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\n");
}

#[test]
fn admitted_work_keeps_its_slot_across_a_daemon_crash() {
    let w = install("echo called >> \"$TRACE\"; while test -e \"$TRACE.wait\"; do sleep .05; done; exit 13");
    let mut server = foreground(&w, 30);
    let wait = w.root.join("trace.wait");
    fs::write(&wait, "").unwrap();
    let first = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("first command", || w.root.join("trace").exists());
    server.kill().unwrap();
    server.wait().unwrap();
    let second = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("second command blocked by old slot", || daemon(&w, "status")["waiting"] == 1);
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\n");
    fs::remove_file(wait).unwrap();
    for child in [first, second] {
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(13), "{}", text(&out.stderr));
    }
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\ncalled\n");
}

#[test]
fn unavailable_service_before_ownership_runs_once_and_never_overwrites_an_unrelated_socket_path() {
    let w = install("echo called >> \"$TRACE\"; exit 9");
    let dir = w.state.join("daemon");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("gate"), "existing file").unwrap();
    let out = tool(&w, "cargo").arg("test").output().unwrap();
    assert_eq!(out.status.code(), Some(9));
    assert!(text(&out.stderr).contains("running ungated here"), "{}", text(&out.stderr));
    assert_eq!(text(&out.stderr).lines().count(), 1);
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\n");
    assert_eq!(fs::read_to_string(dir.join("gate")).unwrap(), "existing file");
    assert_eq!(fs::read_dir(w.state.join("runs")).unwrap().count(), 0);
}

fn save_output(w: &World) {
    writeln!(fs::OpenOptions::new().append(true).open(&w.config).unwrap(), "\nsave_output=true").unwrap();
}

fn saved_logs(w: &World) -> Vec<std::path::PathBuf> {
    fs::read_dir(w.state.join("runs")).unwrap().map(|p| p.unwrap().path().join("log")).filter(|p| p.is_file()).collect()
}

#[test]
fn capture_is_opt_in_and_leaves_interactive_or_redirected_streams_alone() {
    let w = install("echo agent-output; echo diagnostic >&2; exit 9");
    let run = |cmd: &mut Command| {
        let out = cmd.arg("test").output().unwrap();
        assert_eq!(out.status.code(), Some(9), "{out:?}");
        assert!(text(&out.stderr).ends_with("diagnostic\n"));
        out.stdout
    };
    assert_eq!(run(&mut tool(&w, "cargo")), b"agent-output\n");
    save_output(&w);
    let review = w.run(&["shims", "status", "--json"]);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&review.stdout).unwrap()["save_output"], true);
    assert_eq!(run(tool(&w, "cargo").env("XT_NO_LOG", "1")), b"agent-output\n");
    assert_eq!(run(tool(&w, "cargo").stdin(Stdio::piped())), b"agent-output\n");
    let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let fd: std::os::fd::OwnedFd = socket.into();
    run(tool(&w, "cargo").stdout(Stdio::from(fd)));
    let dst = w.root.join("redirect");
    run(tool(&w, "cargo").stdout(fs::File::create(&dst).unwrap()));
    assert_eq!(fs::read(dst).unwrap(), b"agent-output\n");
    assert!(saved_logs(&w).is_empty());
    assert_eq!(run(tool(&w, "cargo").env("XT_NO_MERGE", "1")), b"agent-output\n");
    let logs = saved_logs(&w);
    assert_eq!(logs.len(), 1);
    assert_eq!(fs::metadata(&logs[0]).unwrap().permissions().mode() & 0o777, 0o600);
    let result = w.run(&["logs", "--recent", "10", "--search", "DIAGNOSTIC", "-i", "--json"]);
    assert!(result.status.success(), "{result:?}");
    assert!(
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("diagnostic")
    );
}

fn sharing_fixture() -> (World, std::process::Child) {
    shared_command(false)
}

fn shared_command(capture: bool) -> (World, std::process::Child) {
    let w = install(
        r#"
        printf 'prefix\000\377'
        printf 'early-stderr\n' >&2
        echo called >> "$TRACE"
        while test -e "$TRACE.wait"; do sleep .05; done
        printf 'suffix'
        printf 'late-stderr\n' >&2
        exit 19
    "#,
    );
    if capture {
        save_output(&w);
    }
    fs::write(w.root.join("trace.wait"), "").unwrap();
    let first = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("first command", || w.root.join("trace").exists());
    (w, first)
}

#[test]
fn shares_active_output_including_binary_prefix_and_exit_without_a_second_slot() {
    let (w, first) = shared_command(true);
    wait_until("live output", || {
        saved_logs(&w).iter().any(|p| fs::read(p).unwrap().windows(8).any(|b| b == b"prefix\0\xff"))
    });
    let second = tool(&w, "cargo").arg("test").spawn().unwrap();
    w.wait_for_runs("joined run", 1);
    let ps = text(&w.run(&["ps"]).stdout);
    let joined = ps.lines().find(|s| s.contains("joined run")).unwrap().split_whitespace().next().unwrap();
    let report = w.run(&["logs", joined, "--placement"]);
    assert!(text(&report.stdout).contains("joined_to"), "{}", text(&report.stderr));
    let original = serde_json::from_slice::<serde_json::Value>(&report.stdout).unwrap()["joined_to"].clone();
    let live = w.run(&["logs", joined, "--search", "prefix", "--json"]);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&live.stdout).unwrap()["run"], original);
    fs::remove_file(w.root.join("trace.wait")).unwrap();
    for (child, word) in [(first, "running on"), (second, "joined run")] {
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(19), "{}", text(&out.stderr));
        assert_eq!(out.stdout, b"prefix\0\xffsuffix");
        let err = text(&out.stderr);
        assert!(err.starts_with(&format!("xt: {word}")), "{err}");
        assert_eq!(err.split_once('\n').unwrap().1, "early-stderr\nlate-stderr\n");
    }
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\n");
    assert!(!w.state.join("runs").join(joined).join("usage.json").exists());
    let logs = saved_logs(&w);
    assert_eq!(logs.len(), 1);
    assert!(!w.state.join("runs").join(joined).join("log").exists());
    let saved = fs::read(&logs[0]).unwrap();
    assert!(text(&saved).contains("late-stderr"));
    assert!(text(&saved).contains("suffix"));
    assert_eq!(w.run(&["logs", joined]).stdout, saved);
    for n in ["1", "10"] {
        let found = w.run(&["logs", "--recent", n, "--search", "suffix", "--json"]);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&found.stdout).unwrap()["run"], original);
    }
}

#[test]
fn cancelling_a_joined_caller_does_not_cancel_the_original_command() {
    let (w, mut first) = sharing_fixture();
    let second = tool(&w, "cargo").arg("test").spawn().unwrap();
    w.wait_for_runs("joined run", 1);
    let ps = text(&w.run(&["ps"]).stdout);
    let joined = ps.lines().find(|s| s.contains("joined run")).unwrap().split_whitespace().next().unwrap();
    let out = w.run(&["cancel", joined]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(second.wait_with_output().unwrap().status.code(), Some(130));
    assert!(first.try_wait().unwrap().is_none());
    fs::remove_file(w.root.join("trace.wait")).unwrap();
    assert_eq!(first.wait_with_output().unwrap().status.code(), Some(19));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\n");
}

#[test]
fn changed_secret_arguments_ignored_files_and_opt_out_keep_runs_separate() {
    let (w, first) = sharing_fixture();
    let secret = tool(&w, "cargo").arg("test").env("API_SECRET", "private").spawn().unwrap();
    let args = tool(&w, "cargo").args(["test", "different"]).spawn().unwrap();
    let single = tool(&w, "cargo").arg("test").env("XT_NO_MERGE", "1").spawn().unwrap();
    wait_until("distinct callers queued", || daemon(&w, "status")["waiting"] == 3);
    fs::write(w.repo.join("ignored.txt"), "changed").unwrap();
    let dirty = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("changed tree queued", || daemon(&w, "status")["waiting"] == 4);
    fs::remove_file(w.root.join("trace.wait")).unwrap();
    for child in [first, secret, args, single, dirty] {
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(19), "{}", text(&out.stderr));
        assert!(text(&out.stderr).contains("running on here"));
    }
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\n".repeat(5));
}

#[test]
fn losing_the_relay_fails_only_joined_clients_and_never_retries() {
    let (w, first) = sharing_fixture();
    let second = tool(&w, "cargo").arg("test").spawn().unwrap();
    w.wait_for_runs("joined run", 1);
    let pid = daemon(&w, "status")["pid"].as_i64().unwrap() as i32;
    // SAFETY: the pid is the authenticated server of this private fixture.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    let follower = second.wait_with_output().unwrap();
    assert_eq!(follower.status.code(), Some(125), "{}", text(&follower.stderr));
    fs::remove_file(w.root.join("trace.wait")).unwrap();
    let out = first.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(19), "{}", text(&out.stderr));
    assert_eq!(out.stdout, b"prefix\0\xffsuffix");
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\n");
}

#[test]
#[ignore = "starts 36 simultaneous identical tool invocations"]
fn burst_of_36_matching_shims_shares_one_tool_execution() {
    let (w, first) = shared_command(true);
    let mut clients = vec![first];
    clients.extend((1..36).map(|_| tool(&w, "cargo").arg("test").spawn().unwrap()));
    w.wait_for_runs("joined run", 35);
    fs::remove_file(w.root.join("trace.wait")).unwrap();
    for child in clients {
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(19), "{}", text(&out.stderr));
        assert_eq!(out.stdout, b"prefix\0\xffsuffix");
    }
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "called\n");
    let logs = saved_logs(&w);
    assert_eq!(logs.len(), 1);
    let saved = text(&fs::read(&logs[0]).unwrap());
    assert_eq!(saved.matches("prefix").count(), 1);
    assert_eq!(saved.matches("suffix").count(), 1);
    let recent = w.run(&["logs", "--recent", "10", "--search", "suffix", "--json"]);
    assert!(serde_json::from_slice::<serde_json::Value>(&recent.stdout).unwrap()["matched"].as_bool().unwrap());
}

#[test]
fn unsigned_or_forged_stop_cannot_shut_down_the_daemon() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixStream,
    };
    let w = install("exit 0");
    let mut server = foreground(&w, 30);
    let socket = w.state.join("daemon/gate");
    let socket = if socket.exists() {
        socket
    } else {
        let root = w.state.canonicalize().unwrap();
        let digest = ring::digest::digest(&ring::digest::SHA256, root.as_os_str().as_encoded_bytes());
        let prefix: String = digest.as_ref()[..16].iter().map(|v| format!("{v:02x}")).collect();
        // SAFETY: geteuid has no preconditions.
        std::path::PathBuf::from(format!("/tmp/xt-{}-{prefix}/gate", unsafe { libc::geteuid() }))
    };
    for value in [
        serde_json::json!({"op":"stop"}),
        serde_json::json!({
            "device":"00".repeat(32),"sequence":0,"request":{"op":"stop"},"signature":"00".repeat(64)
        }),
    ] {
        let mut peer = BufReader::new(UnixStream::connect(&socket).unwrap());
        peer.get_ref().set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
        let mut line = String::new();
        peer.read_line(&mut line).unwrap();
        let hello: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(hello["version"], 2);
        assert_eq!(hello["challenge"].as_str().unwrap().len(), 64);
        writeln!(peer.get_mut(), "{value}").unwrap();
        line.clear();
        peer.read_line(&mut line).unwrap();
        assert!(line.is_empty() || line.contains("invalid signature"), "{line}");
        assert_eq!(daemon(&w, "status")["pid"], server.id());
    }
    assert_eq!(daemon(&w, "stop")["type"], "stopped");
    assert!(server.wait().unwrap().success());
}

fn overflow(script: &str, box_config: &str, intercept: &str) -> World {
    let w = install(script);
    let mut config = fs::read_to_string(&w.config)
        .unwrap()
        .replace("[targets.box]", &format!("[targets.box]\npass_env=['TRACE','CALLER']\n{box_config}"));
    config.push_str(&format!("\nmove=true\nmove_after='0s'\ntargets=['box']\n{intercept}\n"));
    fs::write(&w.config, config).unwrap();
    assert!(w.run(&["hold", "here"]).status.success());
    w
}

fn moved(w: &World, mut cmd: Command) -> std::process::Output {
    let mut child = cmd.spawn().unwrap();
    let start = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed().as_secs() >= 15 {
            let _ = child.kill();
            let placement = fs::read_dir(w.state.join("runs"))
                .unwrap()
                .flatten()
                .map(|p| fs::read_to_string(p.path().join("placement.json")).unwrap_or_default())
                .collect::<Vec<_>>();
            panic!("timed out {placement:?}, stderr {}", text(&child.wait_with_output().unwrap().stderr));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn overflow_preserves_nested_dirty_tree_argv_and_exit_125_once() {
    let w = overflow(
        r#"
        echo "$XT_TARGET" >> "$TRACE"
        printf '%s\n' "$XT_TARGET" "$XT_DIRTY" "$CALLER" "$UNLISTED" "$@"
        cat s.txt new.txt
        echo "remote stderr" >&2
        exit 125
    "#,
        "setup='echo ignored; echo diagnostic >&2'",
        "",
    );
    fs::write(w.repo.join("sub/s.txt"), "changed\n").unwrap();
    fs::write(w.repo.join("sub/new.txt"), "new\n").unwrap();
    let mut cmd = tool(&w, "cargo");
    cmd.current_dir(w.repo.join("sub")).env("CALLER", "one").env("UNLISTED", "hidden").args([
        "test",
        "a b",
        "$(touch surprise)",
        "",
        "it's",
    ]);
    let out = moved(&w, cmd);
    let err = text(&out.stderr);
    assert_eq!(text(&out.stdout), "box\n1\none\n\ntest\na b\n$(touch surprise)\n\nit's\nchanged\nnew\n", "{err}");
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert_eq!(err.lines().count(), 2, "{err}");
    assert!(err.starts_with("xt: running on box") && err.ends_with("remote stderr\n"), "{err}");
    assert!(!w.src(1).join("sub/surprise").exists());
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "box\n");
    let run = fs::read_dir(w.state.join("runs")).unwrap().next().unwrap().unwrap().path();
    assert!(run.join("usage.json").is_file());
    assert!(!run.join("log").exists());
    assert!(!fs::read_to_string(run.join("meta.json")).unwrap().contains("surprise"));
    assert!(fs::read_to_string(run.join("remote.json")).unwrap().contains("Discharged"));
}

#[test]
fn overflow_saves_only_the_accepted_tools_output() {
    let w = overflow(
        "echo remote-out; echo remote-error >&2; exit 17",
        "setup='echo private-setup >&2'",
        "save_output=true",
    );
    let mut cmd = tool(&w, "cargo");
    cmd.args(["test", "private-argument"]);
    let out = moved(&w, cmd);
    assert_eq!(out.status.code(), Some(17), "{out:?}");
    assert!(text(&out.stderr).starts_with("xt: running on box"));
    assert_eq!(out.stdout, b"remote-out\n");
    let logs = saved_logs(&w);
    assert_eq!(logs.len(), 1);
    let log = fs::read_to_string(&logs[0]).unwrap();
    assert!(matches!(log.as_str(), "remote-out\nremote-error\n" | "remote-error\nremote-out\n"), "{log}");
}

#[test]
fn overflow_build_returns_only_declared_outputs() {
    let w = overflow(
        "mkdir -p dist; echo built > dist/output.bin; echo private > dist/other; chmod +x dist/output.bin",
        "",
        "fetch={build=['dist/*.bin']}",
    );
    let mut cmd = tool(&w, "cargo");
    cmd.arg("build");
    let out = moved(&w, cmd);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(w.repo.join("dist/output.bin")).unwrap(), "built\n");
    assert_ne!(fs::metadata(w.repo.join("dist/output.bin")).unwrap().permissions().mode() & 0o100, 0);
    assert!(!w.repo.join("dist/other").exists());
}

fn placement_contains(w: &World, term: &str) -> bool {
    fs::read_dir(w.state.join("runs"))
        .unwrap()
        .flatten()
        .any(|p| fs::read_to_string(p.path().join("placement.json")).unwrap_or_default().contains(term))
}

#[test]
fn overflow_declined_before_launch_requeues_without_leaking_setup() {
    let w = overflow(
        "echo here >> \"$TRACE\"; echo local-output; exit 8",
        r#"setup='echo secret >&2; exit 2'"#,
        "save_output=true",
    );
    let child = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("setup declined", || placement_contains(&w, "declined before launch"));
    assert!(saved_logs(&w).is_empty());
    assert!(!w.root.join("trace").exists());
    assert!(w.run(&["release", "here"]).status.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(8), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "here\n");
    assert_eq!(text(&out.stderr).lines().count(), 1);
    assert!(text(&out.stderr).starts_with("xt: running on here"));
    let dir = fs::read_dir(w.state.join("runs")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(fs::read_to_string(dir.join("log")).unwrap(), "local-output\n");
    assert_eq!(fs::read_to_string(dir.join("remote.json")).unwrap(), r#"{"local":"discharged"}"#);
    assert_eq!(fs::read_dir(w.state.join("runs")).unwrap().count(), 1);
}

#[test]
fn overflow_stays_local_for_sensitive_inputs_and_when_room_exists() {
    let w = overflow("echo called >> \"$TRACE\"", "", "");
    let mut jobs = vec![];
    for args in [&["build"][..], &["test", "--updateSnapshot"], &["test", "--fix=true"], &["test", "/tmp/file"]] {
        jobs.push(tool(&w, "cargo").args(args).spawn().unwrap());
    }
    jobs.push(tool(&w, "npm").args(["run", "e2e"]).spawn().unwrap());
    jobs.push(tool(&w, "cargo").arg("test").env("INSTA_UPDATE", "always").spawn().unwrap());
    jobs.push(tool(&w, "cargo").arg("test").stdin(Stdio::piped()).spawn().unwrap());
    wait_until("all local tickets", || daemon(&w, "status")["waiting"] == jobs.len());
    assert!(w.run(&["release", "here"]).status.success());
    for child in jobs {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success() && text(&out.stderr).starts_with("xt: running on here"), "{}", text(&out.stderr));
    }
    let out = tool(&w, "cargo").arg("test").output().unwrap();
    assert!(text(&out.stderr).starts_with("xt: running on here"));
    assert_eq!(fs::read_dir(&w.host).unwrap().count(), 0);
}

#[test]
fn overflow_keeps_nested_git_and_filtered_checkout_semantics_local() {
    for module in [true, false] {
        let w = overflow("echo ran >> \"$TRACE\"; echo \"$PWD\"", "", "");
        if module {
            common::submodule::module(&w.repo, &w.root.join("dep"), "kit");
        } else {
            fs::write(w.repo.join(".gitattributes"), "a.txt filter=lfs\n").unwrap();
        }
        let child = tool(&w, "cargo").arg("test").spawn().unwrap();
        wait_until("kept local", || placement_contains(&w, "declined before launch"));
        assert!(!w.host.join("app.git").exists());
        assert!(w.run(&["release", "here"]).status.success());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout).trim(), w.repo.to_str().unwrap());
        assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "ran\n");
    }
}

#[test]
fn overflow_committed_policy_keeps_local_changes_on_this_machine() {
    let w = overflow("cat a.txt", "tree='committed'", "");
    fs::write(w.repo.join("a.txt"), "local\n").unwrap();
    let child = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("tree declined", || placement_contains(&w, "declined before launch"));
    assert!(!w.host.join("app.git").exists());
    assert!(w.run(&["release", "here"]).status.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(text(&out.stdout), "local\n");
}

#[test]
fn overflow_lost_stream_after_launch_never_replays() {
    let w = overflow("echo \"$XT_TARGET\" >> \"$TRACE\"; exit 7", "", "");
    let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-ssh");
    let wrapper = w.root.join("lost");
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/bash
case "$*" in
  *" 1 offer "*) "{}" "$@"; exit 255;;
  *) exec "{}" "$@";;
esac
"#,
            fake.display(),
            fake.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        &w.config,
        fs::read_to_string(&w.config).unwrap().replace(fake.to_str().unwrap(), wrapper.to_str().unwrap()),
    )
    .unwrap();
    let mut cmd = tool(&w, "cargo");
    cmd.arg("test");
    let out = moved(&w, cmd);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("stream lost"));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "box\n");
}

#[test]
fn overflow_four_agents_fill_two_local_and_two_ssh_slots() {
    four_agents(false);
}

#[test]
fn overflow_four_agents_can_find_failures_by_execution_target() {
    four_agents(true);
}

fn four_agents(capture: bool) {
    let w = overflow(
        r#"
        if [ "$CALLER" = warm ]; then
            if [ -z "$XT_TARGET" ]; then sleep 4; fi
            exit 0
        fi
        [ -n "$XT_TARGET" ] || XT_TARGET=here
        echo "$CALLER $XT_TARGET" >> "$TRACE"
        i=0
        until [ -f "$TRACE.release" ]; do
            sleep 0.1
            i=$((i+1))
            [ $i -lt 200 ] || exit 99
        done
        printf '%s\0hello\n' "$CALLER"
        echo "err $CALLER" >&2
        exit "$CALLER"
    "#,
        "",
        if capture { "save_output=true" } else { "" },
    );
    fs::write(&w.config, fs::read_to_string(&w.config).unwrap().replace("slots = 1", "slots = 2")).unwrap();
    let start = |caller: &str| {
        let mut cmd = tool(&w, "cargo");
        cmd.arg("test").env("CALLER", caller).env("CLAUDECODE", "1");
        cmd
    };
    let remote = moved(&w, start("warm"));
    assert!(remote.status.success(), "{}", text(&remote.stderr));
    assert!(w.run(&["release", "here"]).status.success());
    let local = start("warm").output().unwrap();
    assert!(local.status.success(), "{}", text(&local.stderr));
    let jobs: Vec<_> = (1..=4).map(|i| start(&i.to_string()).spawn().unwrap()).collect();
    let trace = || fs::read_to_string(w.root.join("trace")).unwrap_or_default();
    wait_until("four tools concurrently executing", || trace().lines().count() == 4);
    fs::write(w.root.join("trace.release"), "").unwrap();
    assert_eq!(trace().matches("here").count(), 2);
    assert_eq!(trace().matches("box").count(), 2);
    for (i, child) in (1..=4).zip(jobs) {
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(i), "{}", text(&out.stderr));
        assert_eq!(out.stdout, format!("{i}\0hello\n").as_bytes());
        assert!(text(&out.stderr).ends_with(&format!("err {i}\n")));
        assert_eq!(text(&out.stderr).lines().count(), 2);
    }
    assert!(placement_contains(&w, "earlier estimated finish"));
    if capture {
        for target in ["here", "box"] {
            let records = w.run(&["logs", "--recent", "2", "--failed", "--target", target, "-s", "err ", "--json"]);
            assert!(records.status.success(), "{}", text(&records.stderr));
            let rows: Vec<serde_json::Value> =
                text(&records.stdout).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
            assert_eq!(rows.len(), 2, "{target}: {rows:?}");
            assert_ne!(rows[0]["run"], rows[1]["run"]);
            for caller in trace().lines().filter_map(|line| line.strip_suffix(&format!(" {target}"))) {
                assert!(rows.iter().any(|row| row["text"] == format!("err {caller}")), "{target}: {rows:?}");
            }
        }
    }
}

#[test]
fn overflow_cancel_before_and_after_launch_stops_the_group() {
    for setup in [true, false] {
        let w = overflow(
            "echo tool >> \"$TRACE\"; exec sleep 30",
            if setup { r#"setup='echo setup >> "$TRACE"; exec sleep 30'"# } else { "" },
            "",
        );
        let child = tool(&w, "cargo").arg("test").spawn().unwrap();
        wait_until("setup or tool", || w.root.join("trace").is_file());
        let id = fs::read_dir(w.state.join("runs")).unwrap().next().unwrap().unwrap().file_name();
        let out = w.run(&["cancel", id.to_str().unwrap()]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let result = child.wait_with_output().unwrap();
        assert_eq!(result.status.code(), Some(130), "{}", text(&result.stderr));
        assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), if setup { "setup\n" } else { "tool\n" });
        wait_until("remote group cleaned", || {
            fs::read_to_string(w.host.join("run/1.pgid")).is_ok_and(|s| s.is_empty())
        });
    }
}

#[test]
fn overflow_respects_the_rust_pin_without_changing_the_local_command() {
    let w = overflow(
        r#"if test "$1" = --version; then echo 'cargo 1.70.0'; exit; fi
echo "$PWD $*" >> "$TRACE"; exit 23"#,
        "",
        "",
    );
    let rustc = w.root.join("real/rustc");
    fs::write(&rustc, "#!/bin/sh\necho 'rustc 1.70.0'\n").unwrap();
    fs::set_permissions(rustc, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(w.repo.join("rust-toolchain.toml"), "[toolchain]\nchannel='1.85'\n").unwrap();
    let child = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("remote version mismatch recorded", || {
        fs::read_dir(w.state.join("runs"))
            .unwrap()
            .flatten()
            .any(|r| fs::read_to_string(r.path().join("placement.json")).is_ok_and(|s| s.contains("needs rust@1.85")))
    });
    assert!(!w.root.join("trace").exists());
    assert!(w.run(&["release", "here"]).status.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(23), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), format!("{} test\n", w.repo.display()));
    daemon(&w, "stop");
}

#[test]
fn overflow_unreachable_before_checkout_waits_for_room_here() {
    let w = overflow("echo local >> \"$TRACE\"", "", "");
    let config = fs::read_to_string(&w.config).unwrap();
    let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-ssh");
    fs::write(&w.config, config.replace(fake.to_str().unwrap(), "/usr/bin/false")).unwrap();
    let child = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("probe failure recorded", || w.state.join("capacity/box.json").is_file());
    assert!(!w.root.join("trace").exists());
    assert!(w.run(&["release", "here"]).status.success());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "local\n");
}

#[test]
fn overflow_symlink_destination_cannot_write_outside_the_tree_or_replay() {
    let w = overflow("echo box >> \"$TRACE\"; mkdir -p dist; echo built > dist/out", "", "fetch={build=['dist/out']}");
    let dest = w.root.join("elsewhere");
    fs::create_dir(&dest).unwrap();
    fs::write(w.repo.join(".gitignore"), "dist\n").unwrap();
    std::os::unix::fs::symlink(&dest, w.repo.join("dist")).unwrap();
    let mut cmd = tool(&w, "cargo");
    cmd.arg("build");
    let out = moved(&w, cmd);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("unsafe output directory"));
    assert!(!dest.join("out").exists());
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "box\n");
}

#[test]
fn overflow_browser_requires_opt_in_and_missing_artifacts_preserve_failure() {
    let w = overflow("echo \"$XT_TARGET\"; exit 41", "browser = true", "fetch={browser=['reports/failure.log']}");
    let mut cmd = tool(&w, "npm");
    cmd.args(["run", "e2e"]);
    let out = moved(&w, cmd);
    assert_eq!(out.status.code(), Some(41), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "box\n");
    assert!(text(&out.stderr).contains("could not retrieve"));
}

#[test]
fn overflow_declines_untracked_credentials_before_delivery() {
    let w = overflow("echo here", "", "");
    fs::write(w.repo.join(".env.local"), "example").unwrap();
    let child = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("credentials stay local", || placement_contains(&w, "declined before launch"));
    assert!(!w.host.join("app.git").exists());
    assert!(w.run(&["release", "here"]).status.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(text(&out.stdout), "here\n");
}

#[test]
fn enrolled_agent_shim_signs_without_exposing_credentials_and_rechecks_revocation() {
    let w = install(r#"echo "$XT_KEY/$ALLOWED_TOKEN/$OTHER_TOKEN" >> "$TRACE""#);
    let token = common::agent(&w, &["here"], 0);
    let start = || {
        tool(&w, "cargo")
            .env("XT_KEY", &token)
            .env("ALLOWED_TOKEN", "yes")
            .env("OTHER_TOKEN", "no")
            .arg("test")
            .spawn()
            .unwrap()
    };
    let result = start().wait_with_output().unwrap();
    assert!(result.status.success(), "{}", text(&result.stderr));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "/yes/\n");
    assert!(w.run(&["hold", "here"]).status.success());
    let waiting = start();
    w.wait_for_runs("queued", 1);
    assert!(w.run(&["device", "import", w.root.join("revoke.json").to_str().unwrap()]).status.success());
    let result = waiting.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(125), "{}", text(&result.stderr));
    w.run(&["release", "here"]);
    assert_eq!(start().wait_with_output().unwrap().status.code(), Some(125));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "/yes/\n");
}

#[test]
fn persistent_local_admission_is_shared_and_cannot_be_stopped_while_a_tool_runs() {
    let w = install("echo ready > \"$TRACE\"; read line; echo \"$line\"");
    let mut server = Command::new(env!("CARGO_BIN_EXE_xtd"))
        .args(["serve", "--persistent"])
        .env_clear()
        .env("XT_CONFIG", &w.config)
        .env("XT_STATE_DIR", &w.state)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("persistent daemon", || daemon(&w, "status")["pid"] == server.id());
    assert_eq!(daemon(&w, "start")["idle_seconds"], 0);
    assert!(text(&w.run(&["daemon", "status"]).stdout).contains("persistent"));
    let mut child = tool(&w, "cargo").arg("test").stdin(Stdio::piped()).spawn().unwrap();
    wait_until("tool started", || w.root.join("trace").exists());
    assert!(!w.run(&["daemon", "stop"]).status.success());
    assert_eq!(daemon(&w, "status")["pid"], server.id());
    writeln!(child.stdin.take().unwrap(), "resumed").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(text(&out.stdout), "resumed\n");
    assert_eq!(daemon(&w, "stop")["type"], "stopped");
    assert!(server.wait().unwrap().success());
}

#[test]
fn dedicated_service_preview_needs_no_credentials_or_desktop_config() {
    let w = World::new("");
    let cmd = |extra: &[&str]| {
        let mut cmd = w.xt(&["setup", "xtd"]);
        cmd.args(extra).env("XT_CONFIG", w.root.join("absent.toml")).env("XT_STATE_DIR", w.root.join("empty"));
        cmd
    };
    let out = cmd(&["--worker", "--print"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(out.stdout, include_bytes!("../examples/worker/crosstown-worker.service"));
    assert!(!w.root.join("empty").exists());
    for flags in [
        &["--worker", "--print", "--uninstall"][..],
        &["--worker", "--control", "drain", "--print"],
        &["--worker", "--pair-at", "127.0.0.1:0", "--print"],
        &["--control", "status"],
        &["--pair-at", "127.0.0.1:0"],
    ] {
        let out = cmd(flags).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{flags:?} {}", text(&out.stderr));
    }
    assert!(!cmd(&["--worker", "--print"]).env("XT_KEY", "invalid").output().unwrap().status.success());
    assert!(!w.root.join("empty").exists());
}

#[test]
fn service_preview_is_read_only_and_uses_absolute_paths_without_exporting_credentials() {
    let w = World::new("");
    let state = w.root.join("new & private").join("queue");
    let cmd = || {
        let mut c = w.xt(&["setup", "xtd", "--print"]);
        c.env("HOME", &w.root)
            .env("XDG_CONFIG_HOME", w.root.join("settings"))
            .env("XT_STATE_DIR", &state)
            .env("UNRELATED_TOKEN", "secret-value");
        c
    };
    let preview = cmd().output().unwrap();
    assert!(preview.status.success(), "{}", text(&preview.stderr));
    let body = text(&preview.stdout);
    assert!(body.contains("--persistent") && !body.contains("secret-value"));
    assert!(!state.exists() && !w.root.join("settings").exists() && !w.root.join("Library").exists());
    assert!(!cmd().env("XT_KEY", "invalid").output().unwrap().status.success());
    assert!(!cmd().arg("--uninstall").output().unwrap().status.success());
    assert!(!w.run(&["setup", "shims", "--uninstall"]).status.success());
    #[cfg(target_os = "macos")]
    {
        let file = w.root.join("preview.plist");
        fs::write(&file, &body).unwrap();
        let check = Command::new("/usr/bin/plutil").arg("-lint").arg(&file).output().unwrap();
        assert!(check.status.success(), "{}", text(&check.stdout));
        assert!(body.contains("new &amp; private"));
    }
    #[cfg(target_os = "linux")]
    assert!(body.contains("new & private") && body.contains("WantedBy=default.target"));
}

#[test]
fn overflow_combines_provider_and_machine_tags_for_each_command_class() {
    let w = overflow(
        "echo \"${XT_TARGET:-here}\"",
        "provider='lab'\ntags=['engine=19.3']",
        "needs={browser=['browser>=126','engine>=19','engine<20','pool=west'],test=['pool=east']}\n[providers.lab]\ntags=['pool=west','browser=127.1']",
    );
    let mut cmd = tool(&w, "npm");
    cmd.args(["run", "e2e"]);
    let out = moved(&w, cmd);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "box\n");
    let child = tool(&w, "cargo").arg("test").spawn().unwrap();
    wait_until("different class stays local", || placement_contains(&w, "box lacks pool=east"));
    assert!(w.run(&["release", "here"]).status.success());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "here\n");
}

#[test]
fn overflow_mismatches_keep_the_original_invocation_local() {
    for (tags, needs, missing) in [
        ("pool=west", "pool=west", "browser"),
        ("browser=117','browser=134", "browser>=122','browser<130", "browser>=122"),
        ("browser','cap:isolated", "cap:isolated", "cap:isolated"),
    ] {
        let w = overflow(
            "echo \"${XT_TARGET:-here}\"",
            &format!("tags=['{tags}']"),
            &format!("needs={{browser=['{needs}']}}"),
        );
        let child = tool(&w, "npm").args(["run", "e2e"]).spawn().unwrap();
        wait_until("remote capability mismatch", || placement_contains(&w, &format!("box lacks {missing}")));
        assert!(!w.host.join("app.git").exists());
        assert!(w.run(&["release", "here"]).status.success());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "here\n");
    }
}

#[test]
#[ignore = "requires jj on PATH and local sockets"]
fn jujutsu_overflow_uses_the_working_copy_and_keeps_omitted_files_local() {
    let jj = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("jj"))
        .find(|exe| exe.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    for omitted in [false, true] {
        let mut w = overflow("echo \"${XT_TARGET:-here}\" >> \"$TRACE\"; cat a.txt extra", "", "");
        common::jujutsu::init(&mut w, false);
        std::os::unix::fs::symlink(&jj, w.root.join("real/jj")).unwrap();
        if omitted {
            common::jujutsu::jj(&w, &["config", "set", "--repo", "snapshot.auto-track", "none()"]);
        }
        fs::write(w.repo.join("a.txt"), "updated\n").unwrap();
        fs::write(w.repo.join("extra"), "new\n").unwrap();
        let mut cmd = tool(&w, "cargo");
        common::jujutsu::setup(&mut cmd, &w);
        cmd.env_remove("XT_TARGET").arg("test");
        let out = if omitted {
            let child = cmd.spawn().unwrap();
            wait_until("omitted file keeps job here", || placement_contains(&w, "declined before launch"));
            assert!(w.run(&["release", "here"]).status.success());
            child.wait_with_output().unwrap()
        } else {
            moved(&w, cmd)
        };
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "updated\nnew\n");
        assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), if omitted { "here\n" } else { "box\n" });
    }
}

#[test]
fn browser_measurement_needs_explicit_opt_in_before_automatic_movement() {
    for opt_in in [false, true] {
        let needs = if opt_in { "needs={browser=['tool:browser','browser>=130']}" } else { "" };
        let w = overflow("echo \"${XT_TARGET:-here}\"", "", needs);
        let bin = w.root.join("real/chrome-headless-shell");
        fs::write(
            &bin,
            "#!/bin/sh\ntest \"$1\" = --version || exit 99\necho 'Google Chrome for Testing 153.0.8010.12'\n",
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let mut cmd = tool(&w, "npm");
        cmd.args(["run", "e2e"]);
        if opt_in {
            let out = moved(&w, cmd);
            assert_eq!(text(&out.stdout), "box\n", "{}", text(&out.stderr));
        } else {
            let child = cmd.spawn().unwrap();
            wait_until("browser needs opt in", || placement_contains(&w, "box lacks browser"));
            assert!(w.run(&["release", "here"]).status.success());
            assert_eq!(text(&child.wait_with_output().unwrap().stdout), "here\n");
        }
    }
}

#[test]
fn worker_queue_offers_keep_the_shim_launch_gate() {
    let w = overflow("echo \"$XT_TARGET\"; echo ran >> \"$TRACE\"", "worker_queue=true", "");
    fs::write(w.host.join("queue.toml"), "slots=1").unwrap();
    let mut cmd = tool(&w, "npm");
    cmd.arg("test");
    let out = moved(&w, cmd);
    assert_eq!(text(&out.stdout), "box\n", "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "ran\n");
}

#[test]
fn signed_worker_queue_interception_runs_once_without_forwarding_the_key() {
    let w = overflow(r#"echo "$XT_TARGET/$XT_KEY" >> "$TRACE""#, "worker_queue=true", "");
    let key = common::agent(&w, &["here", "box"], 0);
    let pin: serde_json::Value = serde_json::from_slice(&fs::read(w.state.join("identity/pin.json")).unwrap()).unwrap();
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("worker_queue=true", &format!("worker_queue=true\nworker_device={}", pin["device"]));
    fs::write(&w.config, cfg).unwrap();
    fs::write(
        w.host.join("queue.toml"),
        format!("slots=1\n[trust]\nstate_dir='{}'\ntarget='box'\nallow_agents=true\n", w.state.display()),
    )
    .unwrap();
    let mut cmd = tool(&w, "npm");
    cmd.arg("test").env("XT_KEY", key);
    let out = moved(&w, cmd);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap(), "box/\n");
}

#[test]
fn overflow_selected_by_cli_moves_only_after_apply() {
    let w = install(r#"echo "$XT_TARGET""#);
    let preview = w.run(&["overflow", "-t", "box", "--after", "0s"]);
    assert!(preview.status.success(), "{}", text(&preview.stderr));
    assert!(text(&preview.stdout).contains("Preview"));
    assert!(!fs::read_to_string(&w.config).unwrap().contains("move"));
    let apply = w.run(&["overflow", "-t", "box", "--after", "0s", "--apply"]);
    assert!(apply.status.success(), "{}", text(&apply.stderr));
    assert!(w.run(&["hold", "here"]).status.success());
    let mut command = tool(&w, "cargo");
    command.arg("test");
    let output = moved(&w, command);
    assert_eq!(text(&output.stdout), "box\n", "{}", text(&output.stderr));
    assert!(w.run(&["overflow", "--off", "--apply"]).status.success());
    assert!(w.run(&["release", "here"]).status.success());
    let out = tool(&w, "cargo").arg("test").output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!text(&out.stdout).contains("box"));
    assert!(text(&w.run(&["shims", "status"]).stdout).contains("shims on"));
}

#[test]
fn capture_settings_only_affect_future_shims_and_explain_missing_output() {
    let w = install("echo captured-for-test");
    let capture = |args: &[&str]| {
        let out = w.run(args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let run = |cmd: &mut Command, reason: &str| {
        let out = cmd.arg("test").output().unwrap();
        assert!(out.status.success());
        let report = capture(&["ps", "--all", "--json"]);
        let m = report["runs"].as_array().unwrap().iter().find(|r| r["shim_capture"] == reason).unwrap();
        m["id"].as_str().unwrap().to_owned()
    };
    let original = fs::read(&w.config).unwrap();
    let disabled = run(&mut tool(&w, "cargo"), "off");
    let preview = capture(&["shims", "capture", "on", "--json"]);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["written"], false);
    assert!(!w.xt(&["shims", "capture", "on", "--apply"]).env("XT_KEY", "invalid").output().unwrap().status.success());
    assert_eq!(fs::read(&w.config).unwrap(), original);
    assert_eq!(capture(&["shims", "capture", "on", "--apply", "--json"])["written"], true);
    assert_eq!(capture(&["shims", "--json"])["enabled"], true);
    assert!(!capture(&["shims", "capture", "on", "--apply", "--json"])["written"].as_bool().unwrap());
    let suppressed = run(tool(&w, "cargo").env("XT_NO_LOG", "1"), "opted_out");
    let piped_input = run(tool(&w, "cargo").stdin(Stdio::piped()), "incompatible_streams");
    let saved = run(&mut tool(&w, "cargo"), "requested");
    assert_eq!(saved_logs(&w).len(), 1);
    for (id, reason) in [(&disabled, "capture was off"), (&suppressed, "XT_NO_LOG"), (&piped_input, "/dev/null")] {
        let out = w.run(&["logs", id, "--follow"]);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains(reason), "{}", text(&out.stderr));
    }
    assert_eq!(capture(&["shims", "capture", "off", "--apply", "--json"])["save_output"], false);
    assert_eq!(text(&w.run(&["logs", &saved]).stdout), "captured-for-test\n");
    let search = w.run(&["logs", "--recent", "10", "--search", "captured-for-test", "--json"]);
    assert!(search.status.success());
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&search.stdout).unwrap()["run"], saved);
}

#[test]
fn changing_capture_keeps_identical_callers_on_their_original_policy() {
    for initial in [false, true] {
        let (w, first) = shared_command(initial);
        let change = if initial { "off" } else { "on" };
        let update = w.run(&["shims", "capture", change, "--apply"]);
        assert!(update.status.success(), "{}", text(&update.stderr));
        let second = tool(&w, "cargo").arg("test").spawn().unwrap();
        wait_until("distinct policy queued", || daemon(&w, "status")["waiting"] == 1);
        fs::remove_file(w.root.join("trace.wait")).unwrap();
        for cmd in [first, second] {
            let out = cmd.wait_with_output().unwrap();
            assert_eq!(out.status.code(), Some(19), "{}", text(&out.stderr));
            assert!(text(&out.stderr).contains("running on"));
        }
        assert_eq!(fs::read_to_string(w.root.join("trace")).unwrap().lines().count(), 2);
        let logs = saved_logs(&w);
        assert_eq!(logs.len(), 1);
        let meta = fs::read(logs[0].with_file_name("meta.json")).unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&meta).unwrap()["shim_capture"], "requested");
    }
}
