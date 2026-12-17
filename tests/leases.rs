mod common;
use common::{World, text, wait_until};
use std::{fs, os::unix::fs::PermissionsExt, process::Stdio};

fn ok(w: &World, args: &[&str]) -> String {
    let out = w.run(args);
    assert!(out.status.success(), "{args:?} {}", text(&out.stderr));
    text(&out.stdout).trim().to_owned()
}
fn lease(w: &World, ttl: &str, idle: &str) -> String {
    let id = ok(w, &["lease", "-t", "here", "--ttl", ttl, "--idle", idle]);
    assert!(id.starts_with("l-"));
    id
}
fn states(w: &World) -> serde_json::Value {
    serde_json::from_str(&ok(w, &["leases", "--all", "--json"])).unwrap()
}

fn foreground(w: &World, target: &str, idle: &str) -> (std::process::Child, String) {
    use std::io::{BufRead, BufReader};
    let mut holder = w
        .xt(&["lease", "--foreground", "-t", target, "--ttl", "1m", "--idle", idle])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut id = String::new();
    BufReader::new(holder.stdout.take().unwrap()).read_line(&mut id).unwrap();
    assert!(id.starts_with("l-"), "{id}");
    (holder, id.trim().to_owned())
}

#[test]
fn foreground_lost_local_holder_stops_separate_exec_and_returns_slot() {
    let w = World::new("");
    let (mut holder, id) = foreground(&w, "here", "40s");
    let command = w.xt(&["exec", &id, "--", "echo $$ > pg; exec sleep 40"]).spawn().unwrap();
    wait_until("running", || w.repo.join("pg").is_file());
    holder.kill().unwrap();
    holder.wait().unwrap();
    let pg = fs::read_to_string(w.repo.join("pg")).unwrap().trim().parse().unwrap();
    wait_until("supervisor reaped command", || !common::alive_group(pg));
    assert_eq!(command.wait_with_output().unwrap().status.code(), Some(130));
    assert_eq!(states(&w)["leases"][0]["state"], "expired");
    assert_eq!(ok(&w, &["run", "-t", "here", "--", "echo returned"]), "returned");
}

#[test]
fn foreground_renewal_does_not_reset_idle_or_ttl() {
    let w = World::new("");
    let (mut holder, id) = foreground(&w, "here", "4s");
    let before = states(&w);
    assert_eq!(before["leases"][0]["holder"], "foreground");
    wait_until("idle lease expires", || holder.try_wait().unwrap().is_some());
    assert!(holder.wait().unwrap().success());
    let after = states(&w);
    assert_eq!(after["leases"][0]["state"], "expired");
    assert_eq!(before["leases"][0]["expires_us"], after["leases"][0]["expires_us"]);
    assert_eq!(before["leases"][0]["ready_us"], after["leases"][0]["ready_us"]);
    assert!(!w.run(&["exec", &id, "--", "true"]).status.success());
}

#[test]
fn foreground_worker_renews_past_grace_and_releases_on_eof() {
    let w = World::new("");
    let (mut holder, id) = foreground(&w, "box", "45s");
    std::thread::sleep(crosstown::worker_queue::HEARTBEAT_TIMEOUT + std::time::Duration::from_secs(1));
    assert!(remote_busy(&w));
    assert_eq!(ok(&w, &["exec", &id, "--", "echo renewed"]), "renewed");
    holder.kill().unwrap();
    holder.wait().unwrap();
    wait_until("worker released after disconnect", || !remote_busy(&w));
    assert!(!w.run(&["exec", &id, "--", "touch forbidden"]).status.success());
    ok(&w, &["release", &id]);
    assert!(!w.src(1).join("forbidden").exists());
}

#[test]
fn foreground_worker_times_out_silent_holder_even_during_exec() {
    let w = World::new("");
    let (mut holder, id) = foreground(&w, "box", "45s");
    let mut command = w.xt(&["exec", &id, "--", "echo $$ > pg; exec sleep 40"]).spawn().unwrap();
    wait_until("remote running", || w.src(1).join("pg").is_file());
    let pg = fs::read_to_string(w.src(1).join("pg")).unwrap().trim().parse().unwrap();
    struct Resume<'a>(&'a std::process::Child);
    impl Drop for Resume<'_> {
        fn drop(&mut self) {
            // SAFETY: the borrowed child is still unreaped, even on panic.
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGCONT);
            }
        }
    }
    // SAFETY: holder is the unreaped child of this test. Leave its pipe open.
    unsafe { assert_eq!(libc::kill(holder.id() as i32, libc::SIGSTOP), 0) };
    let resume = Resume(&holder);
    wait_until("worker reaped with no further requests", || !common::alive_group(pg) && !remote_busy(&w));
    drop(resume);
    wait_until("stale lease cannot revive", || holder.try_wait().unwrap().is_some());
    assert_eq!(command.wait().unwrap().code(), Some(130));
    assert!(!w.run(&["exec", &id, "--", "true"]).status.success());
}

#[test]
fn watch_lost_while_ready_releases_local_capacity() {
    let w = World::new("");
    let mut owner = w.xt(&["watch", "-t", "here", "--", "touch ignored.txt"]).spawn().unwrap();
    wait_until("watch now idle", || w.repo.join("ignored.txt").exists() && states(&w)["leases"][0]["state"] == "ready");
    let leases = states(&w);
    let watch = &leases["leases"][0];
    assert_eq!(watch["holder"], "watch");
    let attempt = w.run(&["exec", watch["id"].as_str().unwrap(), "--", "touch forbidden"]);
    assert_eq!(attempt.status.code(), Some(125));
    assert!(text(&attempt.stderr).contains("reserved for xt watch"));
    assert!(!w.repo.join("forbidden").exists());
    owner.kill().unwrap();
    owner.wait().unwrap();
    assert_eq!(states(&w)["leases"][0]["state"], "expired");
}

#[test]
fn repeated_exec_pins_directory_and_slot_but_gets_distinct_runs() {
    let w = World::new("");
    let id = lease(&w, "1m", "30s");
    let one = ok(&w, &["exec", &id, "--", "echo $XT_RUN; echo hi > $XT_SLOT_DIR/reusable"]);
    fs::write(w.repo.join("a.txt"), "new").unwrap();
    let out = w
        .xt(&[
            "exec",
            &id,
            "--sync",
            "--fetch",
            "a.txt",
            "--",
            "echo $XT_RUN $XT_LEASE $XT_SLOT; cat $XT_SLOT_DIR/reusable a.txt; exit 17",
        ])
        .current_dir(&w.root)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(17), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let two = stdout.split_whitespace().next().unwrap();
    assert_ne!(one, two);
    assert_eq!(stdout, format!("{two} {id} 1\nhi\nnew"));
    assert_eq!(fs::read_to_string(w.repo.join("xt-out").join(two).join("a.txt")).unwrap(), "new");
    assert!(ok(&w, &["logs", two]).contains("hi"));
    ok(&w, &["release", &id]);
    ok(&w, &["release", &id]);
    assert_eq!(states(&w)["leases"][0]["state"], "released");
    assert_eq!(w.run(&["exec", &id, "--", "false"]).status.code(), Some(125));
}

#[test]
fn queued_run_waits_behind_lease_and_idle_clock_restarts_after_busy() {
    let w = World::new("");
    let id = lease(&w, "15s", "2s");
    let mut queued = w.xt(&["run", "-t", "here", "--", "touch got-slot"]).stderr(Stdio::null()).spawn().unwrap();
    ok(&w, &["exec", &id, "--", "sleep 2.2"]);
    assert!(!w.repo.join("got-slot").exists());
    assert_eq!(states(&w)["leases"][0]["state"], "ready");
    wait_until("idle lease returned slot", || queued.try_wait().unwrap().is_some());
    assert!(w.repo.join("got-slot").exists());
    assert_eq!(states(&w)["leases"][0]["state"], "expired");
}

#[test]
fn ttl_stops_an_active_run_and_cannot_be_extended() {
    let w = World::new("");
    let id = lease(&w, "2s", "1h");
    let o = w.run(&["exec", &id, "--timeout", "1m", "--", "echo $$ > pid; sleep 15"]);
    assert_eq!(o.status.code(), Some(124), "{}", text(&o.stderr));
    let pid = fs::read_to_string(w.repo.join("pid")).unwrap().trim().parse().unwrap();
    assert!(!common::alive_group(pid));
    assert_eq!(states(&w)["leases"][0]["state"], "expired");
    ok(&w, &["run", "-t", "here", "--", "true"]);
}

#[test]
fn release_busy_and_recover_after_client_crash() {
    for crash in [false, true] {
        let w = World::new("");
        let id = lease(&w, "30s", "30s");
        let mut run = w.xt(&["exec", &id, "--", "echo $$ > pid; sleep 20"]).stderr(Stdio::null()).spawn().unwrap();
        wait_until("busy", || w.repo.join("pid").is_file());
        assert_eq!(states(&w)["leases"][0]["state"], "busy");
        assert_eq!(w.run(&["exec", &id, "--", "touch duplicate"]).status.code(), Some(125));
        if crash {
            run.kill().unwrap();
            run.wait().unwrap();
        }
        ok(&w, &["release", &id]);
        let status = run.wait().unwrap();
        if !crash {
            assert_eq!(status.code(), Some(130));
        }
        assert_eq!(states(&w)["leases"][0]["state"], "released");
        assert!(!w.repo.join("duplicate").exists());
        let pid = fs::read_to_string(w.repo.join("pid")).unwrap().trim().parse().unwrap();
        assert!(!common::alive_group(pid));
        ok(&w, &["run", "-t", "here", "--", "true"]);
    }
}

#[test]
fn constraints_and_target_holds_cannot_be_bypassed() {
    let w = World::new("");
    for opts in [["-t", "missing"], ["--ttl", "0"], ["--need", "cap:nope"]] {
        let mut args = vec!["lease"];
        if opts[0] != "-t" {
            args.extend(["-t", "here"]);
        }
        args.extend(opts);
        assert_eq!(w.run(&args).status.code(), Some(125));
    }
    let id = lease(&w, "1m", "1m");
    ok(&w, &["hold", "here"]);
    assert_eq!(w.run(&["exec", &id, "--", "touch bad"]).status.code(), Some(125));
    ok(&w, &["release", "here"]);
    ok(&w, &["exec", &id, "--", "true"]);
    fs::write(&w.config, "[targets.here]\nkind='ssh'\nhost='unused'\nwork_dir='/unused'\n").unwrap();
    assert_eq!(w.run(&["exec", &id, "--", "touch bad"]).status.code(), Some(125));
    assert!(!w.repo.join("bad").exists());
    ok(&w, &["release", &id]);
}

fn input(w: &World, args: &[&str], keys: &[u8]) -> std::process::Output {
    use std::io::Write;
    let mut p = w.xt(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    p.stdin.take().unwrap().write_all(keys).unwrap();
    p.wait_with_output().unwrap()
}

#[test]
fn tty_exec_receives_input_and_terminal_output() {
    let w = World::new("");
    let id = lease(&w, "10s", "10s");
    let out =
        input(&w, &["exec", &id, "--tty", "--", "test -t 0 && test -t 1 && read word && echo heard-$word"], b"there\n");
    assert!(out.status.success(), "{} {}", text(&out.stdout), text(&out.stderr));
    assert!(text(&out.stdout).contains("heard-there"));
    ok(&w, &["release", &id]);
}

#[test]
fn session_detaches_then_resumes_the_same_terminal_by_name_and_id() {
    let w = World::new("");
    let id = ok(
        &w,
        &[
            "session",
            "-t",
            "here",
            "--ttl",
            "20s",
            "--detach",
            "--name",
            "work",
            "--",
            "test -t 0 && test -t 1 || exit 90; echo ready; read x; echo first-$x; touch progress; read y; echo $x-$y; exit 42",
        ],
    );
    assert!(ok(&w, &["sessions", "--json"]).contains("work"));
    assert_eq!(w.run(&["session", "-t", "here", "--name", "work", "--", "false"]).status.code(), Some(125));
    assert_eq!(w.run(&["exec", &id, "--", "false"]).status.code(), Some(125));
    let first = input(&w, &["attach", "work"], b"alpha\n\x1d");
    assert!(first.status.success(), "{}", text(&first.stderr));
    wait_until("terminal continues between attachments", || w.repo.join("progress").exists());
    let second = input(&w, &["attach", &id], b"beta\n");
    assert_eq!(second.status.code(), Some(42), "{} {}", text(&second.stdout), text(&second.stderr));
    let out = text(&second.stdout);
    assert_eq!(out.matches("first-alpha").count(), 1);
    assert!(out.contains("ready") && out.contains("alpha-beta"), "{out}");
    assert_eq!(ok(&w, &["sessions"]), "");
    ok(&w, &["run", "-t", "here", "--", "true"]);
}

#[test]
fn attached_session_reports_fast_exit_and_release_stops_detached_program() {
    let w = World::new("");
    let out = w.run(&["session", "-t", "here", "--ttl", "15s", "--", "echo ran; exit 23"]);
    assert_eq!(out.status.code(), Some(23), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("ran"));
    let id = ok(&w, &["session", "-t", "here", "--ttl", "20s", "--detach", "--", "echo $$ > pid; sleep 30"]);
    wait_until("session started", || w.repo.join("pid").exists());
    ok(&w, &["release", &id]);
    assert_eq!(ok(&w, &["sessions"]), "");
    let pid = fs::read_to_string(w.repo.join("pid")).unwrap().trim().parse().unwrap();
    assert!(!common::alive_group(pid));
}

#[test]
fn session_policy_enforced_before_launch() {
    let w = World::new("sessions=false");
    assert_eq!(w.run(&["session", "-t", "here", "--detach", "--", "touch no"]).status.code(), Some(125));
    assert!(!w.repo.join("no").exists());
}

#[test]
fn a_dead_terminal_owner_is_recovered_by_the_next_waiter() {
    let w = World::new("");
    let _id = ok(&w, &["session", "-t", "here", "--detach", "--ttl", "30s", "--", "echo $$ > child; sleep 30"]);
    wait_until("started", || w.repo.join("child").is_file());
    let leases = states(&w);
    let run = leases["leases"][0]["run"].as_str().unwrap();
    let meta: serde_json::Value =
        serde_json::from_slice(&fs::read(w.state.join("runs").join(run).join("meta.json")).unwrap()).unwrap();
    let owner = meta["pid"].as_u64().unwrap();
    assert!(owner > 1);
    // SAFETY: the owner belongs to this disposable session.
    assert_eq!(unsafe { libc::kill(owner as i32, libc::SIGKILL) }, 0);
    wait_until("lost owner", || states(&w)["leases"][0]["state"] == "unresolved");
    let mut next = w.xt(&["run", "-t", "here", "--", "true"]).stderr(Stdio::null()).spawn().unwrap();
    wait_until("next command", || next.try_wait().unwrap().is_some());
    assert!(next.wait().unwrap().success());
    let pid = fs::read_to_string(w.repo.join("child")).unwrap().trim().parse().unwrap();
    assert!(!common::alive_group(pid));
    assert_eq!(states(&w)["leases"][0]["state"], "released");
}

#[test]
fn only_one_exec_can_win_a_simultaneous_claim() {
    let w = World::new("");
    let id = lease(&w, "20s", "20s");
    let mut children: Vec<_> = (0..5)
        .map(|_| {
            w.xt(&["exec", &id, "--", "echo started >> count; while ! test -e done; do sleep .1; done"])
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    wait_until("others refused", || {
        children.iter_mut().map(|c| usize::from(c.try_wait().unwrap().is_some())).sum::<usize>() == 4
    });
    fs::write(w.repo.join("done"), "").unwrap();
    let mut codes: Vec<_> = children.iter_mut().map(|c| c.wait().unwrap().code().unwrap()).collect();
    codes.sort();
    assert_eq!(codes, [0, 125, 125, 125, 125]);
    assert_eq!(fs::read_to_string(w.repo.join("count")).unwrap(), "started\n");
    ok(&w, &["release", &id]);
}

#[test]
#[ignore = "starts 36 concurrent xt clients"]
fn burst_of_36_clients_respects_a_reserved_slot() {
    reserved_burst(false);
}

#[test]
#[ignore = "starts 36 concurrent xt clients"]
fn burst_of_36_clients_respects_a_foreground_slot() {
    reserved_burst(true);
}

fn reserved_burst(live: bool) {
    let w = World::new("");
    let cfg = fs::read_to_string(&w.config).unwrap().replace("slots = 1", "slots = 3");
    fs::write(&w.config, cfg).unwrap();
    let (holder, id) = if live {
        let (child, id) = foreground(&w, "here", "1m");
        (Some(child), id)
    } else {
        (None, lease(&w, "3m", "3m"))
    };
    let slot = ok(&w, &["exec", &id, "--", "echo $XT_SLOT"]);
    let mut work: Vec<_> = (0..36)
        .map(|i| {
            let line = format!(r#"mkdir job-{i} && echo "$XT_SLOT""#);
            w.xt(&["run", "-t", "here", "--", &line]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
        })
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    for job in work.drain(..) {
        let out = job.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        let assigned = text(&out.stdout).trim().to_owned();
        assert_ne!(assigned, slot);
        seen.insert(assigned);
    }
    assert_eq!(seen.len(), 2);
    assert_eq!(ok(&w, &["exec", &id, "--", "echo $XT_SLOT"]), slot);
    ok(&w, &["release", &id]);
    if let Some(mut holder) = holder {
        wait_until("foreground holder exits after release", || holder.try_wait().unwrap().is_some());
        assert!(holder.wait().unwrap().success());
    }
    let targets: serde_json::Value = serde_json::from_str(&ok(&w, &["targets", "--json"])).unwrap();
    let here = targets["targets"].as_array().unwrap().iter().find(|t| t["name"] == "here").unwrap();
    assert_eq!(here["free_slots"], serde_json::json!([1, 2, 3]));
}

#[test]
fn rapid_detach_flushes_input_before_the_client_exits() {
    let w = World::new("");
    let id = ok(
        &w,
        &[
            "session",
            "-t",
            "here",
            "--ttl",
            "15s",
            "--detach",
            "--",
            "for i in {1..11}; do read -r word; echo received-$word; done",
        ],
    );
    for i in 1..=10 {
        let out = input(&w, &["attach", &id], format!("{i}\n\x1d").as_bytes());
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    let out = input(&w, &["attach", &id], b"last\n");
    assert!(out.status.success(), "{} {}", text(&out.stdout), text(&out.stderr));
    let transcript = text(&out.stdout);
    for i in 1..=10 {
        assert!(transcript.contains(&format!("received-{i}\r\n")), "{transcript}");
    }
    assert!(transcript.contains("received-last"));
}

fn ssh_lease(w: &World) -> String {
    ok(w, &["lease", "-t", "box", "--ttl", "1m", "--idle", "40s"])
}
fn remote_busy(w: &World) -> bool {
    // Sample the worker slot directly. A full inventory can take longer
    // than the short lease we're checking, especially on a busy Mac.
    let probe = std::process::Command::new(env!("CARGO_BIN_EXE_xtd"))
        .args(["1", "probe"])
        .arg(&w.host)
        .arg("1")
        .output()
        .unwrap();
    assert!(probe.status.success(), "{}", text(&probe.stderr));
    serde_json::from_slice::<serde_json::Value>(&probe.stdout).unwrap()["slots"][0]["busy"].as_bool().unwrap()
}

#[test]
fn ssh_lease_keeps_the_remote_checkout_and_sync_replaces_it() {
    let w = World::new("");
    fs::write(w.repo.join("a.txt"), "initial").unwrap();
    let id = ssh_lease(&w);
    assert!(remote_busy(&w));
    fs::write(w.repo.join("a.txt"), "new").unwrap();
    let first = ok(&w, &["exec", &id, "--", "echo $XT_LEASE $XT_SLOT; cat a.txt; echo remote > a.txt; touch left"]);
    assert_eq!(first, format!("{id} 1\ninitial"));
    assert_eq!(ok(&w, &["exec", &id, "--", "test -f left && cat a.txt"]), "remote");
    let fetched = w.root.join("fetched");
    let o = w.run(&[
        "exec",
        &id,
        "--sync",
        "--fetch",
        "result",
        "--out",
        fetched.to_str().unwrap(),
        "--",
        "test ! -e left || exit 20; cp a.txt result; cat result; exit 17",
    ]);
    assert_eq!(o.status.code(), Some(17), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "new");
    assert_eq!(fs::read_to_string(fetched.join("result")).unwrap(), "new");
    assert_eq!(ok(&w, &["exec", &id, "--", "cat result"]), "new");
    assert!(remote_busy(&w));
    ok(&w, &["release", &id]);
    assert!(!remote_busy(&w));
    assert_eq!(states(&w)["leases"][0]["state"], "released");
}

#[test]
fn ssh_lease_is_exclusive_across_independent_state_directories() {
    let w = World::new("");
    let id = ssh_lease(&w);
    let other = w.root.join("other");
    let mut client = w.xt(&["lease", "-t", "box", "--ttl", "25s"]);
    client.env("XT_STATE_DIR", &other);
    let mut waiting = client.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    wait_until("other device probed the shared host", || other.join("capacity/box.json").is_file());
    assert!(waiting.try_wait().unwrap().is_none());
    assert!(remote_busy(&w));
    assert_eq!(ok(&w, &["exec", &id, "--", "echo valid"]), "valid");
    ok(&w, &["release", &id]);
    let second = waiting.wait_with_output().unwrap();
    assert!(second.status.success(), "{}", text(&second.stderr));
    let next = text(&second.stdout);
    assert_ne!(id, next.trim());
    ok(&w, &["release", &id]);
    assert!(remote_busy(&w));
    let release = w.xt(&["release", next.trim()]).env("XT_STATE_DIR", &other).output().unwrap();
    assert!(release.status.success(), "{}", text(&release.stderr));
    assert!(!remote_busy(&w));
}

#[test]
fn ssh_lease_expiry_is_enforced_by_the_remote_keeper() {
    let w = World::new("");
    let id = ok(&w, &["lease", "-t", "box", "--idle", "2s", "--ttl", "1m"]);
    assert!(remote_busy(&w));
    std::thread::sleep(std::time::Duration::from_millis(2250));
    assert!(!remote_busy(&w));
    assert_eq!(w.run(&["exec", &id, "--", "touch late"]).status.code(), Some(125));
    assert_eq!(states(&w)["leases"][0]["state"], "expired");
    assert!(!w.src(1).join("late").exists());
}

#[test]
fn ssh_release_stops_an_active_lease_command_before_returning() {
    let w = World::new("");
    let id = ssh_lease(&w);
    let p = w
        .xt(&["exec", &id, "--", "echo $$ > pg; sleep 40"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("remote running", || w.src(1).join("pg").is_file());
    let pid = fs::read_to_string(w.src(1).join("pg")).unwrap().trim().parse().unwrap();
    ok(&w, &["release", &id]);
    let out = p.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out.stderr));
    assert!(!common::alive_group(pid));
    assert!(!remote_busy(&w));
    assert_eq!(states(&w)["leases"][0]["state"], "released");
}

#[test]
fn ssh_terminal_keeps_state_between_input_channels() {
    let w = World::new("");
    let id = ok(
        &w,
        &[
            "session",
            "-t",
            "box",
            "--name",
            "remote",
            "--ttl",
            "25s",
            "--detach",
            "--",
            "test -t 0 && test -t 1 || exit 91; echo $$ > shell-pid; echo ready; read first; echo one-$first; touch progress; read second; echo $first-$second; exit 33",
        ],
    );
    assert!(remote_busy(&w));
    let first = input(&w, &["attach", "remote"], b"alpha\n\x1d");
    assert!(first.status.success(), "{}", text(&first.stderr));
    wait_until("remote shell progress", || w.src(1).join("progress").exists());
    assert!(!w.repo.join("progress").exists());
    let pid = fs::read_to_string(w.src(1).join("shell-pid")).unwrap().trim().parse().unwrap();
    let second = input(&w, &["attach", &id], b"beta\n");
    let transcript = text(&second.stdout);
    assert_eq!(second.status.code(), Some(33), "{transcript} {}", text(&second.stderr));
    assert!(transcript.contains("alpha-beta"), "{transcript}");
    assert_eq!(transcript.matches("one-alpha").count(), 1);
    assert!(!common::alive_group(pid));
    assert!(!remote_busy(&w));
}

#[test]
fn ssh_tty_exec_returns_to_the_same_lease() {
    let w = World::new("");
    let id = ssh_lease(&w);
    let out = input(
        &w,
        &["exec", &id, "--tty", "--timeout", "12s", "--", "test -t 0 && read v && echo got-$v && echo $v > answer"],
        b"example\n",
    );
    assert!(out.status.success(), "{} {}", text(&out.stderr), text(&out.stdout));
    assert!(text(&out.stdout).contains("got-example"));
    assert_eq!(ok(&w, &["exec", &id, "--", "cat answer"]), "example");
    ok(&w, &["release", &id]);
}

#[test]
fn ssh_terminal_never_passes_model_credentials_from_the_client() {
    let w = World::new("");
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("[targets.box]", "[targets.box]\npass_env=['ANTHROPIC_*','OPENAI_*','AMP_*','LABEL']");
    fs::write(&w.config, cfg).unwrap();
    let o = w
        .xt(&[
            "session",
            "-t",
            "box",
            "--ttl",
            "15s",
            "--",
            "test -z \"$ANTHROPIC_API_KEY$OPENAI_API_KEY$AMP_URL\" && echo \"ok-$LABEL\"",
        ])
        .env("LABEL", "allowed")
        .env("ANTHROPIC_API_KEY", "fake-test-value")
        .env("OPENAI_API_KEY", "another-fake-value")
        .env("AMP_URL", "https://amp.example.test")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("ok-allowed"));
}

fn transport(w: &World, faults: &str) {
    let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-ssh");
    let wrapper = w.root.join("instrumented-ssh");
    fs::write(
        &wrapper,
        format!(
            r#"#!/bin/bash
root='{}'
ssh='{}'
case "$*" in
{faults}
esac
exec "$ssh" "$@"
"#,
            w.root.display(),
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
}

#[test]
fn ssh_terminal_reconnects_after_losing_launch_and_partial_output_without_replay() {
    let w = World::new("");
    transport(
        &w,
        r#"
*" 1 terminal "*) echo send >> "$root/launch"; "$ssh" "$@" >/dev/null; exit 255;;
*" 1 follow "*)
    echo follow >> "$root/reads"
    if mkdir "$root/dropped" 2>/dev/null; then "$ssh" "$@" | head -c 5; exit 255; fi;;
"#,
    );
    let o = w.run(&[
        "session",
        "-t",
        "box",
        "--ttl",
        "30s",
        "--",
        "echo once >> launched; printf '0123456789abcdef'; exit 37",
    ]);
    assert_eq!(o.status.code(), Some(37), "{}", text(&o.stderr));
    assert_eq!(o.stdout, b"0123456789abcdef");
    assert_eq!(fs::read_to_string(w.root.join("launch")).unwrap(), "send\n");
    assert_eq!(fs::read_to_string(w.src(1).join("launched")).unwrap(), "once\n");
    assert_eq!(fs::read_to_string(w.root.join("reads")).unwrap(), "follow\nfollow\n");
    assert!(
        !fs::read_dir(w.host.join("run")).unwrap().any(|f| f
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("terminal-"))
    );
}

#[test]
fn foreground_rejects_wrong_grant_and_never_falls_back_to_detached() {
    let w = World::new("");
    transport(
        &w,
        r#"
    *" 1 reserve-live "*) echo 'held l-wrong'; exit 0;;
    *" 1 reserve "*) touch "$root/detached"; exit 255;;
    "#,
    );
    let out = w.run(&["lease", "--foreground", "-t", "box", "--ttl", "15s"]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(out.stdout.is_empty());
    assert!(!w.root.join("detached").exists());
    assert_eq!(states(&w)["leases"][0]["state"], "released");
    assert!(!remote_busy(&w));
}

#[test]
fn foreground_bad_heartbeat_reply_retires_the_original_grant() {
    let w = World::new("");
    transport(
        &w,
        r#"
    *" 1 reserve-live "*) "$ssh" "$@" | { read -r ack; echo "$ack"; read -r -n 1 reply; printf x; cat; }; exit 0;;
    "#,
    );
    let (mut holder, id) = foreground(&w, "box", "45s");
    wait_until("bad reply detected", || holder.try_wait().unwrap().is_some());
    assert_eq!(holder.wait().unwrap().code(), Some(125));
    assert!(!remote_busy(&w));
    assert!(w.host.join("run").join(format!("released-{id}")).is_file());
    assert_eq!(states(&w)["leases"][0]["state"], "released");
}

#[test]
fn ssh_lost_grant_is_retired_even_without_a_command() {
    let w = World::new("");
    transport(&w, r#"*" 1 reserve "*) "$ssh" "$@" > "$root/held"; exit 255;;"#);
    let o = w.run(&["lease", "-t", "box", "--ttl", "30s"]);
    assert_eq!(o.status.code(), Some(125), "{}", text(&o.stderr));
    let l = states(&w);
    assert_eq!(l["leases"][0]["state"], "released");
    let id = l["leases"][0]["id"].as_str().unwrap();
    assert_eq!(fs::read_to_string(w.root.join("held")).unwrap(), format!("held {id}\n"));
    assert!(w.host.join("run").join(format!("released-{id}")).is_file());
    assert!(!remote_busy(&w));
}

#[test]
fn ssh_reconcile_retries_release_after_transport_loss_and_destination_change() {
    let w = World::new("");
    transport(&w, r#"*" 1 release "*) if [[ ! -f "$root/back" ]]; then exit 255; fi;;"#);
    let id = ssh_lease(&w);
    assert_eq!(w.run(&["release", &id]).status.code(), Some(125));
    assert_eq!(states(&w)["leases"][0]["state"], "unresolved");
    fs::write(w.root.join("back"), "").unwrap();
    let config = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, config.replace("builder@box", "builder@different")).unwrap();
    let out = w.run(&["reconcile", &id]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("destination changed"));
    assert!(remote_busy(&w));
    fs::write(&w.config, config).unwrap();
    ok(&w, &["reconcile"]);
    assert_eq!(states(&w)["leases"][0]["state"], "released");
    assert!(!remote_busy(&w));
}

#[test]
fn ssh_reconcile_after_owner_loss_stops_the_command_and_retires_its_grant() {
    let w = World::new("");
    let id = ssh_lease(&w);
    let mut owner = w
        .xt(&["exec", &id, "--", "echo $$ > pg; sleep 40"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("remote running", || w.src(1).join("pg").is_file());
    let pid = fs::read_to_string(w.src(1).join("pg")).unwrap().trim().parse().unwrap();
    owner.kill().unwrap();
    owner.wait().unwrap();
    ok(&w, &["reconcile"]);
    assert!(!common::alive_group(pid));
    assert!(!remote_busy(&w));
    assert_eq!(states(&w)["leases"][0]["state"], "released");
}

#[test]
fn ssh_session_release_reaps_a_detached_terminal() {
    let w = World::new("");
    let id = ok(&w, &["session", "-t", "box", "--detach", "--ttl", "30s", "--", "echo $$ > pg; sleep 40"]);
    wait_until("detached", || w.src(1).join("pg").is_file());
    let pid = fs::read_to_string(w.src(1).join("pg")).unwrap().trim().parse().unwrap();
    ok(&w, &["release", &id]);
    assert!(!common::alive_group(pid));
    assert!(!remote_busy(&w));
}

#[test]
fn ssh_lease_requires_git_and_rejects_sensitive_untracked_files_and_disabled_sessions() {
    let w = World::new("");
    let o = w.xt(&["lease", "-t", "box"]).current_dir(&w.root).output().unwrap();
    assert!(text(&o.stderr).contains("requires a Git repository"));
    fs::write(w.repo.join(".env"), "fake").unwrap();
    let o = w.run(&["lease", "-t", "box"]);
    assert!(text(&o.stderr).contains("look like secrets"), "{}", text(&o.stderr));
    fs::write(
        &w.config,
        fs::read_to_string(&w.config).unwrap().replace("[targets.box]", "[targets.box]\nsessions=false"),
    )
    .unwrap();
    let o = w.run(&["session", "-t", "box", "--detach"]);
    assert!(text(&o.stderr).contains("no eligible"), "{}", text(&o.stderr));
    assert!(!remote_busy(&w));
}

#[test]
fn ssh_terminal_failed_input_channel_can_reattach() {
    let w = World::new("");
    transport(&w, r#"*" 1 keys "*) if mkdir "$root/disconnect" 2>/dev/null; then exit 255; fi;;"#);
    let id = ok(
        &w,
        &["session", "-t", "box", "--detach", "--ttl", "30s", "--", "echo $$ > pg; read word; echo \"got $word\""],
    );
    let out = w.run(&["attach", &id]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("input disconnected"));
    let pid = fs::read_to_string(w.src(1).join("pg")).unwrap().trim().parse().unwrap();
    assert!(common::alive_group(pid));
    let out = input(&w, &["attach", &id], b"resumed\n");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("got resumed"));
    assert!(!common::alive_group(pid));
}

#[test]
fn ssh_lease_rejects_a_replaced_helper_before_checkout() {
    let w = World::new("");
    let id = ssh_lease(&w);
    let helper = fs::read_dir(w.host.join("helpers"))
        .unwrap()
        .find_map(|e| {
            let path = e.unwrap().path();
            (path.extension()?.to_str()? == "xtd").then_some(path)
        })
        .unwrap();
    let original = w.root.join("original");
    fs::rename(&helper, &original).unwrap();
    fs::write(&helper, format!("#!/bin/sh\ntouch '{}'\n", w.root.join("substitute").display())).unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let o = w.run(&["exec", &id, "--", "touch unsafe"]);
    assert_eq!(o.status.code(), Some(125), "{}", text(&o.stderr));
    assert!(!w.root.join("substitute").exists());
    assert!(!w.src(1).join("unsafe").exists());
    fs::rename(&original, &helper).unwrap();
    ok(&w, &["release", &id]);
}

#[test]
fn ssh_session_ports_relay_binary_data_and_close_with_the_session() {
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        time::Duration,
    };
    let w = World::new("");
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    server.set_nonblocking(true).unwrap();
    let remote = server.local_addr().unwrap().port();
    let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
    let mapping = format!("{local}:{remote}");
    let id = ok(&w, &["session", "-t", "box", "--port", &mapping, "--detach", "--ttl", "30s", "--", "sleep 40"]);
    let info = states(&w);
    assert_eq!(info["leases"][0]["ports"][0]["remote"], remote);
    let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, local)).unwrap();
    let mut accepted = None;
    wait_until("forwarded connection", || {
        accepted = server.accept().ok();
        accepted.is_some()
    });
    let mut service = accepted.unwrap().0;
    service.set_nonblocking(false).unwrap();
    for socket in [&client, &service] {
        socket.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    }
    let mut bytes = [0; 4];
    client.write_all(b"q\0\xff?").unwrap();
    service.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"q\0\xff?");
    service.write_all(b"OK\0\x80").unwrap();
    client.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"OK\0\x80");
    ok(&w, &["release", &id]);
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, local)).is_err());
    for mut socket in [&client, &service] {
        match socket.read(&mut bytes) {
            Ok(0) => (),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
            other => panic!("connection still open: {other:?}"),
        }
    }
}

#[test]
fn remote_attachment_never_falls_back_to_ssh_or_local_sessions() {
    let w = World::new("");
    for target in ["here", "box"] {
        let list = w.run(&["sessions", "-t", target, "--json"]);
        assert_eq!(list.status.code(), Some(125));
        assert!(list.stdout.is_empty());
        let join = w.run(&["attach", "-t", target, "l-261216-000000-12345678"]);
        assert_eq!(join.status.code(), Some(125));
        assert!(text(&join.stderr).contains("sharing unavailable"));
    }
    assert!(!w.src(1).exists());
}

#[test]
fn ssh_session_port_refusals_never_start_a_command() {
    use std::net::{Ipv4Addr, TcpListener};
    let w = World::new("");
    let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let number = busy.local_addr().unwrap().port().to_string();
    for (target, spec) in [("here", "3123"), ("box", "0"), ("box", "0.0.0.0:3123"), ("box", number.as_str())] {
        let out =
            w.run(&["session", "-t", target, "--port", spec, "--detach", "--ttl", "20s", "--", "touch bad; sleep 10"]);
        assert!(!out.status.success(), "{target} {spec} {}", text(&out.stdout));
    }
    assert!(!w.src(1).join("bad").exists());
    assert!(!w.repo.join("bad").exists());
    assert!(!remote_busy(&w));
}

#[test]
fn watch_uses_one_lease_and_picks_up_edits_during_a_failing_test() {
    let w = World::new("");
    let trace = w.root.join("events");
    let gate = w.root.join("go");
    let token = common::agent(&w, &["here"], 0);
    let script = format!(
        r#"printf '%s %s %s\n' "$XT_LEASE" "$XT_RUN" "$(cat a.txt)" >> '{}'
        while [ ! -e '{}' ]; do sleep 0.04; done
        exit 9"#,
        trace.display(),
        gate.display()
    );
    let owner = w
        .xt(&["watch", "-t", "here", "--ttl", "45s", "--", &script])
        .env("XT_KEY", &token)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let events = || fs::read_to_string(&trace).unwrap_or_default();
    wait_until("first watch invocation", || events().ends_with(" a1\n"));
    fs::write(w.repo.join("ignored.txt"), "skip").unwrap();
    fs::write(w.repo.join("a.txt"), "a2").unwrap();
    fs::write(&gate, "").unwrap();
    wait_until("edit during preceding command", || events().ends_with(" a2\n"));
    fs::write(w.repo.join("a.txt"), "a3").unwrap();
    wait_until("second edit to dirty file", || events().ends_with(" a3\n"));
    wait_until("watch ready", || states(&w)["leases"][0]["state"] == "ready");
    let state = states(&w);
    let id = state["leases"][0]["id"].as_str().unwrap();
    ok(&w, &["release", id]);
    let out = owner.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(9), "{}", text(&out.stderr));
    let mut seen = std::collections::BTreeSet::new();
    for line in events().lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        assert_eq!(fields[0], id);
        assert!(seen.insert(fields[1].to_owned()));
    }
    assert_eq!(seen.len(), 3);
    assert_eq!(state["leases"][0]["principal"]["name"], "builder");
}

#[test]
fn watch_ssh_syncs_untracked_edits_and_interrupt_releases_the_host() {
    let w = World::new("");
    let trace = w.root.join("events");
    let name = "file with\nnewline";
    fs::write(w.repo.join(name), "initial").unwrap();
    let script = format!("cat '{name}' >> '{}'; echo >> '{}'", trace.display(), trace.display());
    let mut owner =
        w.xt(&["watch", "-t", "box", "--ttl", "50s", "--", &script]).stderr(Stdio::piped()).spawn().unwrap();
    let events = || fs::read_to_string(&trace).unwrap_or_default();
    wait_until("watch on remote", || events() == "initial\n");
    fs::write(w.repo.join(name), "updated").unwrap();
    wait_until("synced new file", || events() == "initial\nupdated\n");
    wait_until("ready", || states(&w)["leases"][0]["state"] == "ready");
    assert!(remote_busy(&w));
    assert!(owner.try_wait().unwrap().is_none());
    // SAFETY: owner is the unreaped child of this test.
    unsafe {
        libc::kill(owner.id() as i32, libc::SIGINT);
    }
    let out = owner.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out.stderr));
    assert!(!remote_busy(&w));
    assert_eq!(events(), "initial\nupdated\n");
}

#[test]
fn watch_ignores_build_output_until_idle_expiry() {
    let w = World::new("");
    let out = w.run(&["watch", "-t", "here", "--idle", "3s", "--ttl", "15s", "--", "echo one >> ignored.txt"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(w.repo.join("ignored.txt")).unwrap(), "one\n");
    assert_eq!(states(&w)["leases"][0]["state"], "expired");
}

#[test]
fn disconnect_waits_for_queued_work_and_an_idle_lease_without_cancelling_them() {
    let w = World::new("");
    ok(&w, &["connect", "local", "--name", "desk"]);
    let original = fs::read(&w.config).unwrap();
    ok(&w, &["hold", "desk"]);
    let mut waiting = w
        .xt(&["run", "-t", "desk", "--", "printf admitted"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("queue ticket", || {
        fs::read_dir(w.state.join("queue")).unwrap().any(|p| p.unwrap().path().extension().is_some_and(|e| e == "json"))
    });
    let remove = ["disconnect", "desk", "--apply"];
    let queued = w.run(&remove);
    let alive = waiting.try_wait().unwrap().is_none();
    ok(&w, &["release", "desk"]);
    let completed = waiting.wait_with_output().unwrap();
    assert!(alive && !queued.status.success(), "{}", text(&queued.stderr));
    assert!(completed.status.success(), "{}", text(&completed.stderr));
    assert_eq!(text(&completed.stdout), "admitted");
    let (mut holder, id) = foreground(&w, "desk", "40s");
    let leased = w.run(&remove);
    let exec = w.run(&["exec", &id, "--", "printf leased"]);
    ok(&w, &["release", &id]);
    assert!(holder.wait().unwrap().success());
    assert!(!leased.status.success());
    assert!(exec.status.success(), "{}", text(&exec.stderr));
    assert_eq!(text(&exec.stdout), "leased");
    assert_eq!(fs::read(&w.config).unwrap(), original);
    ok(&w, &remove);
    assert!(!fs::read_to_string(&w.config).unwrap().contains("desk"));
}
