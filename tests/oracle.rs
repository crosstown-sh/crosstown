mod common;

use std::{fs, process::Stdio};

use common::{World, fake_oracle::FakeOracle, text};

/// A world with an oracle target `vm` on a fake Oracle, its instance at this state and size.
fn world(state: &str, ocpus: f64, extra: &str) -> (World, FakeOracle, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeOracle::start(&dir.path().canonicalize().unwrap(), state, ocpus, ocpus * 2.0);
    let extra = if extra.contains("budget") { extra.to_string() } else { format!("budget = 38.0\n{extra}") };
    let w = World::new(&fake.target(&extra));
    (w, fake, dir)
}

fn lease_log(fake: &FakeOracle) -> String {
    fs::read_to_string(fake.vm_dir.join("lease.log")).unwrap_or_default()
}

fn session(w: &World) -> Option<serde_json::Value> {
    serde_json::from_slice(&fs::read(w.state.join("machines/vm.json")).ok()?).ok()
}

fn ledger(w: &World) -> Vec<serde_json::Value> {
    let dir = w.state.join("ledger");
    let mut out = Vec::new();
    for f in fs::read_dir(dir).unwrap().flatten() {
        for l in fs::read_to_string(f.path()).unwrap().lines() {
            out.push(serde_json::from_str(l).unwrap());
        }
    }
    out
}

#[test]
fn job_returns_summary_and_only_requested_artifacts() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    common::conformance::machine_results(&w, "vm", "ssh");
    let log = lease_log(&fake);
    assert_eq!(log.lines().filter(|l| l.starts_with("take ")).count(), 2);
    assert_eq!(log.lines().filter(|l| l.starts_with("release ")).count(), 2);
    assert_eq!(fake.calls().iter().filter(|op| *op == "POST START").count(), 1);
}

#[test]
fn connector_contract() {
    let (w, _fake, _d) = world("STOPPED", 16.0, "");
    common::conformance::check(&w, "vm", "host", "rented", |args| {
        let mut cmd = w.xt(&["run", "-t", "vm"]);
        cmd.args(args);
        cmd
    });
}

#[test]
fn provider_tags_are_matched_before_acquiring_a_machine() {
    let (w, fake, _d) = world("STOPPED", 16.0, "tags = ['pool=west','image.release=16.10','trust:own']\n");
    for need in ["image.release>=17", "pool=east", "trust:own"] {
        let out = w.run(&["run", "-t", "vm", "--need", need, "--", "true"]);
        assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }
    let out = w.run(&["run", "-t", "vm", "--need", "image.release>=16.2", "--need", "pool=west", "--", "true"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(fake.calls().contains(&"POST START".to_string()));
}

#[test]
fn a_stopped_machine_is_set_to_the_first_size_started_held_and_let_go() {
    let (w, fake, _d) = world("STOPPED", 8.0, "");
    let out = w.run(&["run", "-t", "vm", "--", "echo on the machine; nproc >/dev/null"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "on the machine\n");
    let err = text(&out.stderr);
    assert!(err.contains("setting it to 16 cores and 32 GB"), "{err}");
    assert_eq!(fake.seen.lock().unwrap().resizes, [16.0], "resized once, to the first size");
    assert!(fake.calls().contains(&"POST START".to_string()), "{:?}", fake.calls());
    assert_eq!(fake.seen.lock().unwrap().bad_signatures, 0);
    let log = lease_log(&fake);
    let run = log.lines().next().unwrap().split(' ').nth(1).unwrap().to_string();
    assert_eq!(log.lines().next().unwrap(), format!("take {run} 300"));
    assert_eq!(log.lines().last().unwrap(), format!("release {run} 600"), "{log}");
    // Still up for the linger, and counted until it is seen stopped.
    assert_eq!(fake.state(), "RUNNING");
    let s = session(&w).expect("an open session");
    assert_eq!(s["ocpus"], 16.0);
    assert!(s["bound"].as_u64().unwrap() >= s["started"].as_u64().unwrap() + 600 + 90);
}

#[test]
fn a_machine_still_up_is_used_warm_and_its_size_kept() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    assert_eq!(w.run(&["run", "-t", "vm", "--", "true"]).status.code(), Some(0));
    let first = session(&w).unwrap();
    let starts = fake.calls().iter().filter(|c| c.ends_with("START")).count();
    let out = w.run(&["run", "-t", "vm", "--", "echo again"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "again\n");
    assert_eq!(fake.calls().iter().filter(|c| c.ends_with("START")).count(), starts, "no second start");
    assert!(fake.seen.lock().unwrap().resizes.is_empty(), "16 cores already: no resize");
    assert_eq!(session(&w).unwrap()["started"], first["started"], "the same session");
    assert_eq!(lease_log(&fake).lines().filter(|l| l.starts_with("take ")).count(), 2, "each run takes its own lease");
}

#[test]
fn a_machine_up_too_long_for_the_run_is_restarted_before_it_begins() {
    // Its watchdog stops it at 12 h, whatever the lease: a run of up to an hour taken
    // at 11h30m would be stopped half way.
    let (w, fake, _d) = world("RUNNING", 16.0, "uptime_max = \"12h\"\n");
    fake.up(11 * 3600 + 1800);
    let out = w.run(&["run", "-t", "vm", "--timeout", "1h", "--", "echo fresh"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_eq!(text(&out.stdout), "fresh\n");
    assert!(
        err.contains(
            "up 11h30m, and this run may hold it 1h00m: its watchdog stops it at 12h00m: restarting it for this run"
        ),
        "{err}"
    );
    let calls = fake.calls();
    let stop = calls.iter().position(|c| c == "POST SOFTSTOP").expect("stopped");
    let start = calls.iter().position(|c| c == "POST START").expect("started again");
    assert!(stop < start, "{calls:?}");
    assert!(fake.seen.lock().unwrap().resizes.is_empty(), "the same size, so no resize");
    // Held through the stop: the lease was this run's before it, and after.
    let log = lease_log(&fake);
    let takes: Vec<_> = log.lines().filter(|l| l.starts_with("take ")).collect();
    assert_eq!(takes.len(), 2, "{log}");
    assert_eq!(takes[0], takes[1], "the same run both times: {log}");
    // The session found running closed when it stopped; the run's own is open.
    let closed: Vec<_> = ledger(&w).into_iter().filter(|e| e["core_seconds"].is_number()).collect();
    assert_eq!(closed.len(), 1, "{closed:?}");
    let s = session(&w).expect("the new session");
    assert_eq!(s["ocpus"], 16.0);
    assert_eq!(fake.state(), "RUNNING");
}

#[test]
fn a_machine_up_with_room_for_the_run_is_used_as_it_is() {
    let (w, fake, _d) = world("RUNNING", 16.0, "uptime_max = \"12h\"\n");
    // 10 h up, a run of an hour and 90 s to spare: 11h01m30s, short of 12 h.
    fake.up(10 * 3600);
    let out = w.run(&["run", "-t", "vm", "--timeout", "1h", "--", "echo warm"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "warm\n");
    assert!(!fake.calls().iter().any(|c| c.contains("SOFTSTOP") || c.contains("START")), "{:?}", fake.calls());
    // Without a timeout a run may hold it its full 4 h, which 10 h up has no room for.
    let out = w.run(&["run", "-t", "vm", "--", "echo later"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("this run may hold it 4h00m"), "{}", text(&out.stderr));
    assert!(fake.calls().iter().any(|c| c == "POST SOFTSTOP"));
}

#[test]
fn a_machine_that_cant_say_how_long_it_has_been_up_is_used_as_it_is() {
    let (w, fake, _d) = world("RUNNING", 16.0, "uptime_max = \"12h\"\n");
    fs::write(fake.vm_dir.join("uptime"), "soon\n").unwrap();
    let out = w.run(&["run", "-t", "vm", "--timeout", "1h", "--", "echo used"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("couldn't read how long it has been up; using it as it is"));
    assert!(!fake.calls().iter().any(|c| c.contains("SOFTSTOP")));
}

#[test]
fn a_start_refused_while_the_size_changes_is_tried_again_and_not_counted() {
    let (w, fake, _d) = world("STOPPED", 8.0, "");
    fake.set(|v| v.conflicts_after_resize = 1);
    let out = w.run(&["run", "-t", "vm", "--", "true"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(fake.calls().iter().filter(|c| c.ends_with("START")).count(), 2, "409, then accepted");
    assert!(!w.state.join("machines/vm-refusals.jsonl").exists(), "a 409 isn't a refusal");
}

#[test]
fn no_room_at_the_first_size_starts_the_second_and_records_the_refusal() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    fake.set(|v| v.no_room = vec![16.0]);
    let out = w.run(&["run", "-t", "vm", "--", "true"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("Oracle has no room for 16 cores: Out of host capacity."));
    assert_eq!(fake.seen.lock().unwrap().resizes, [8.0]);
    let refusals = fs::read_to_string(w.state.join("machines/vm-refusals.jsonl")).unwrap();
    let r: serde_json::Value = serde_json::from_str(refusals.lines().next().unwrap()).unwrap();
    assert_eq!(
        (r["ocpus"].as_f64(), r["status"].as_u64(), r["code"].as_str()),
        (Some(16.0), Some(500), Some("InternalError"))
    );
    assert_eq!(r["ad"], "TTpj:TEST-AD-1");
    assert_eq!(session(&w).unwrap()["ocpus"], 8.0, "the session is at the size that started");
    // The refused start cost nothing: its session closed at zero.
    let zero: Vec<_> = ledger(&w).into_iter().filter(|e| e["core_seconds"].is_number()).collect();
    assert_eq!(zero.len(), 1);
    assert_eq!(zero[0]["billed_minutes"], 0.0);
}

#[test]
fn no_room_at_any_size_is_unavailable_and_holds_the_target() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    fake.set(|v| v.no_room = vec![16.0, 8.0]);
    let out = w.run(&["run", "-t", "vm", "--", "echo never"]);
    assert_eq!(out.status.code(), Some(69), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "");
    let err = text(&out.stderr);
    assert!(err.contains("no room for it at any size (16 cores, 8 cores)"), "{err}");
    assert_eq!(fs::read_to_string(w.state.join("machines/vm-refusals.jsonl")).unwrap().lines().count(), 2);
    assert_eq!(fake.state(), "STOPPED");
    assert!(session(&w).is_none(), "nothing ran, nothing open");
    assert!(ledger(&w).iter().all(|e| e["billed_minutes"] == 0.0));
    let targets = text(&w.run(&["targets"]).stdout);
    assert!(targets.contains("vm  oracle  (not auto)  HELD: Oracle has no room for it at any size"), "{targets}");
    assert!(!lease_log(&fake).contains("take"), "never held");
    // A caller handing out slots asks xt left first: not now, so it goes elsewhere.
    let left = w.run(&["left", "vm", "--timeout", "10m"]);
    assert_eq!(left.status.code(), Some(1), "{}", text(&left.stdout));
    assert!(text(&left.stdout).contains("vm: held (Oracle has no room for it at any size"), "{}", text(&left.stdout));
    assert!(text(&left.stdout).contains("more)): not now"), "{}", text(&left.stdout));
}

#[test]
fn a_run_with_a_memory_floor_starts_the_machine_only_at_a_size_that_has_it() {
    let (w, fake, _d) = world("STOPPED", 8.0, "");
    let out = w.run(&["run", "-t", "vm", "--min-memory-gb", "32", "--", "echo big"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "big\n");
    assert_eq!(fake.seen.lock().unwrap().resizes, vec![16.0], "set to the size with 32 GB");
    assert_eq!(session(&w).unwrap()["memory_gbs"], 32.0);
}

#[test]
fn no_room_at_a_size_with_the_memory_is_unavailable_but_the_target_isnt_held() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    fake.set(|v| v.no_room = vec![16.0]);
    let out = w.run(&["run", "-t", "vm", "--min-memory-gb", "32", "--", "echo never"]);
    assert_eq!(out.status.code(), Some(69), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "");
    let err = text(&out.stderr);
    assert!(err.contains("vm: Oracle has no room for it at a size with 32 GB (16 cores)"), "{err}");
    // The smaller size was never tried: it isn't this run's.
    let starts = fake.calls().iter().filter(|c| *c == "POST START").count();
    assert_eq!(starts, 1, "{:?}", fake.calls());
    assert_eq!(fs::read_to_string(w.state.join("machines/vm-refusals.jsonl")).unwrap().lines().count(), 1);
    assert_eq!(fake.state(), "STOPPED");
    assert!(session(&w).is_none());
    // The smaller size may have room for other runs: the target isn't held.
    let targets = text(&w.run(&["targets"]).stdout);
    assert!(!targets.contains("HELD"), "{targets}");
    let left = w.run(&["left", "vm", "--timeout", "10m"]);
    assert_eq!(left.status.code(), Some(0), "{}", text(&left.stdout));
    let out = w.run(&["run", "-t", "vm", "--", "echo small"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(session(&w).unwrap()["memory_gbs"], 16.0, "the next run starts it at the smaller size");
}

#[test]
fn a_run_with_a_memory_floor_wont_take_the_machine_running_smaller() {
    // A run without the floor started it at 8 cores, and it lingers for the next.
    let (w, fake, _d) = world("STOPPED", 8.0, "");
    fake.set(|v| v.no_room = vec![16.0]);
    let out = w.run(&["run", "-t", "vm", "--", "echo small"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    fake.set(|v| v.no_room = vec![]);
    let before = session(&w).unwrap();
    let takes = lease_log(&fake).lines().filter(|l| l.starts_with("take ")).count();
    let calls = fake.calls().len();

    let out = w.run(&["run", "-t", "vm", "--min-memory-gb", "32", "--", "echo never"]);
    assert_eq!(out.status.code(), Some(69), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "");
    let err = text(&out.stderr);
    assert!(err.contains("vm is running with 16 GB of memory, and this run needs 32 GB"), "{err}");
    // Left as it was: not taken, stopped or resized, its session as it was, not held.
    assert_eq!(lease_log(&fake).lines().filter(|l| l.starts_with("take ")).count(), takes);
    assert!(fake.calls()[calls..].iter().all(|c| c.starts_with("GET")), "{:?}", &fake.calls()[calls..]);
    assert_eq!(fake.state(), "RUNNING");
    assert_eq!(session(&w).unwrap(), before);
    assert!(!text(&w.run(&["targets"]).stdout).contains("HELD"));
    // A run that fits takes it warm.
    let out = w.run(&["run", "-t", "vm", "--min-memory-gb", "16", "--", "echo warm"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "warm\n");
    assert!(!fake.calls().iter().any(|c| c.contains("SOFTSTOP")));
}

#[test]
fn a_memory_floor_no_size_has_or_on_a_machine_xt_cant_size_is_refused_at_once() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    let out = w.run(&["run", "-t", "vm", "--min-memory-gb", "64", "--", "echo never"]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("vm has no size with 64 GB of memory"), "{}", text(&out.stderr));
    let out = w.run(&["run", "-t", "box", "--min-memory-gb", "8", "--", "echo never"]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("box can't promise 8 GB of memory"), "{}", text(&out.stderr));
    for bad in ["0", "-1", "lots", "NaN"] {
        let out = w.run(&["run", "-t", "vm", "--min-memory-gb", bad, "--", "echo never"]);
        assert_eq!(out.status.code(), Some(2), "{bad}: {}", text(&out.stderr));
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn a_machine_someone_else_holds_is_unavailable_and_left_alone() {
    let (w, fake, _d) = world("RUNNING", 16.0, "");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    fs::write(fake.vm_dir.join("lease"), format!("held setup {}\n", now + 600)).unwrap();
    let out = w.run(&["run", "-t", "vm", "--", "echo never"]);
    assert_eq!(out.status.code(), Some(69), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("held by something xt didn't start"));
    assert_eq!(fake.state(), "RUNNING", "not stopped: it isn't xt's to stop");
    assert!(!fake.calls().iter().any(|c| c.contains("SOFTSTOP")));
    let left = w.run(&["left", "vm", "--timeout", "10m"]);
    assert_eq!(left.status.code(), Some(1), "held, so not offered again at once: {}", text(&left.stdout));
}

#[test]
fn a_machine_with_a_run_on_it_is_busy_so_a_caller_handing_out_slots_goes_elsewhere() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    let mut holder =
        w.xt(&["run", "-t", "vm", "--", "sleep 4"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    common::wait_until("the run holds the machine", || lease_log(&fake).contains("take "));
    // A run asked for now would only wait behind it: not now, as when it is held.
    let left = w.run(&["left", "vm", "--timeout", "10m"]);
    assert_eq!(left.status.code(), Some(1), "{}", text(&left.stdout));
    assert_eq!(text(&left.stdout), "vm: busy (1 of 1 slots in use): not now\n");
    assert!(holder.wait().unwrap().success());
    let left = w.run(&["left", "vm", "--timeout", "10m"]);
    assert_eq!(left.status.code(), Some(0), "free again: {}", text(&left.stdout));
}

#[test]
fn a_wrong_key_is_refused_and_nothing_starts() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    let text_cfg = fs::read_to_string(&w.config).unwrap();
    let fp = common::fake_oracle::FINGERPRINT.trim();
    fs::write(&w.config, text_cfg.replace(fp, "00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff")).unwrap();
    let out = w.run(&["run", "-t", "vm", "--", "echo never"]);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("Oracle answered 401"), "{}", text(&out.stderr));
    assert!(fake.seen.lock().unwrap().bad_signatures >= 1);
    assert!(fake.seen.lock().unwrap().calls.is_empty());
    assert_eq!(fake.state(), "STOPPED");
    // The key itself never shows.
    let doctor = text(&w.run(&["doctor"]).stdout);
    assert!(doctor.contains("vm (oracle): token from `cat "), "{doctor}");
    assert!(!doctor.contains("PRIVATE KEY") && !doctor.contains("MII"), "{doctor}");
}

#[test]
fn the_budget_refuses_a_run_that_could_pass_it_before_anything_starts() {
    // 16 cores and 32 GB at these prices: 0.1664 an hour. A 10-minute run holds the
    // machine 10 + 3 to start + 10 lingering + 1.5 to stop: 24.5 min, about 0.068.
    let (w, fake, _d) = world("STOPPED", 16.0, "budget = 0.05\n");
    let out = w.run(&["run", "-t", "vm", "--timeout", "10m", "--paid", "always", "--", "echo never"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert!(err.contains("vm has £0.05 of its budget left this month and this run may cost £0.07"), "{err}");
    assert!(
        err.contains("(its timeout 10m00s, plus starting, lingering and stopping); a budget is never passed"),
        "{err}"
    );
    // --paid never is refused for the same reason: the budget, not the paying.
    let never = w.run(&["run", "-t", "vm", "--timeout", "10m", "--paid", "never", "--", "echo never"]);
    assert!(text(&never.stderr).contains("; a budget is never passed"), "{}", text(&never.stderr));
    assert!(fake.seen.lock().unwrap().calls.is_empty(), "refused before any call to Oracle");
    let left = w.run(&["left", "vm", "--timeout", "10m"]);
    assert_eq!(left.status.code(), Some(2), "{}", text(&left.stdout));
    assert!(text(&left.stdout).contains("vm: £0.05 of vm's budget left this month"), "{}", text(&left.stdout));
    let fits = w.run(&["left", "vm", "--timeout", "1m"]);
    assert_eq!(fits.status.code(), Some(0), "1 + 14.5 min fits: {}", text(&fits.stdout));
}

#[test]
fn an_open_session_holds_its_bound_and_closes_when_the_machine_is_seen_stopped() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    assert_eq!(w.run(&["run", "-t", "vm", "--", "true"]).status.code(), Some(0));
    let left = text(&w.run(&["left", "vm", "--timeout", "1m"]).stdout);
    // 11.5 minutes or more held at 0.1664 an hour.
    assert!(left.contains("£38.00 of vm's budget left this month, £0.03 of it held by its open session"), "{left}");
    // The watchdog stops it after the linger.
    fake.set(|v| v.state = "STOPPED".into());
    let usage = text(&w.run(&["usage"]).stdout);
    assert!(usage.contains("vm: STOPPED at 16 cores, 32 GB; closed session"), "{usage}");
    assert!(session(&w).is_none());
    let closed: Vec<_> = ledger(&w).into_iter().filter(|e| e["core_seconds"].is_number()).collect();
    assert_eq!(closed.len(), 1);
    let secs = closed[0]["seconds"].as_f64().unwrap();
    assert!(secs < 60.0, "seen stopped at once: charged to then, not the bound ({secs} s)");
    assert_eq!(closed[0]["core_seconds"].as_f64().unwrap(), secs * 16.0);
    assert!(usage.contains("1 sessions up"), "{usage}");
}

#[test]
fn a_machine_running_past_its_bound_is_stopped_as_an_orphan() {
    let (w, fake, _d) = world("RUNNING", 16.0, "");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    fs::create_dir_all(w.state.join("machines")).unwrap();
    let s = serde_json::json!({"id": "old", "started": now - 4000, "ocpus": 16.0, "memory_gbs": 32.0, "bound": now - 1000, "may_have_run": true});
    fs::write(w.state.join("machines/vm.json"), s.to_string()).unwrap();
    let usage = text(&w.run(&["usage"]).stdout);
    assert!(usage.contains("was RUNNING past its bound; stopped it"), "{usage}");
    assert!(fake.calls().contains(&"POST SOFTSTOP".to_string()));
    assert_eq!(fake.state(), "STOPPED");
    let closed: Vec<_> = ledger(&w).into_iter().filter(|e| e["run"] == "old").collect();
    assert_eq!(closed[0]["seconds"], 3000, "charged to its bound");
}

#[test]
fn a_machine_lost_mid_run_is_stopped_through_the_api() {
    let (w, fake, _d) = world("STOPPED", 16.0, "lease_ttl = \"3s\"\n");
    let vm = fake.vm_dir.clone();
    // The machine stops answering a second into the run; the command itself goes on.
    let out = w.run(&["run", "-t", "vm", "--", &format!("sleep 1; touch {}/down; sleep 7; echo done", vm.display())]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert!(err.contains("unreachable for longer than its lease; stopping it through Oracle's API"), "{err}");
    assert!(err.contains("lost vm during the run; xt stopped it"), "{err}");
    assert!(fake.calls().contains(&"POST SOFTSTOP".to_string()));
    assert_eq!(fake.state(), "STOPPED");
    assert!(session(&w).is_none(), "closed once it was down");
    assert!(!err.contains("cleanup pending"), "{err}");
    assert_eq!(fs::read_to_string(w.state.join("slots/vm/1.lock")).unwrap(), "");
    assert!(!text(&w.run(&["ps", "--all"]).stdout).contains("orphaned"));
}

#[test]
fn a_rented_machine_takes_committed_work_unless_told() {
    let (w, fake, _d) = world("STOPPED", 16.0, "");
    fs::write(w.repo.join("a.txt"), "changed\n").unwrap();
    let out = w.run(&["run", "-t", "vm", "--", "cat a.txt"]);
    assert_eq!(out.status.code(), Some(125));
    assert!(text(&out.stderr).contains("takes committed work only"), "{}", text(&out.stderr));
    assert!(fake.seen.lock().unwrap().calls.is_empty());
    let out = w.run(&["run", "-t", "vm", "--dirty=tracked", "--", "cat a.txt"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "changed\n");
}

const FREE: &str = "oracle_allowance={ocpu_hours=3000,gb_hours=18000,ocpu_sku='B93297',memory_sku='B93298'}\n";
fn usage_rows(cpu: f64, mem: f64) -> Vec<serde_json::Value> {
    use serde_json::json;
    vec![
        json!({"skuPartNumber":"B93297","resourceId":"external","computedQuantity":cpu,"unit":"OCPU Per Hour"}),
        json!({"skuPartNumber":"disk","computedQuantity":200}),
        json!({"skuPartNumber":"B93298","resourceId":"external","computedQuantity":mem,"unit":"Gigabyte Per Hour"}),
    ]
}

#[test]
fn refresh_usage_on_hold_only_queries_billing_and_preserves_the_hold() {
    let (w, fake, _d) = world("RUNNING", 16., FREE);
    fake.set(|v| v.usage = Some(usage_rows(2000., 4000.)));
    // The normal usage command would stop this overdue session.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let overdue = serde_json::json!({"id":"old","started":now - 4000,"ocpus":16.0,"memory_gbs":32.0,"bound":now - 1000,"may_have_run":true});
    fs::create_dir_all(w.state.join("machines")).unwrap();
    fs::write(w.state.join("machines/vm.json"), overdue.to_string()).unwrap();
    assert!(w.run(&["hold", "vm"]).status.success());
    let denied = w.xt(&["usage", "--refresh", "vm"]).env("XT_KEY", "agent").output().unwrap();
    assert!(!denied.status.success() && text(&denied.stderr).contains("member credential"));
    assert!(!w.run(&["usage", "--refresh", "vm", "--month", "2001-01"]).status.success());
    assert!(!w.run(&["usage", "--refresh", "missing"]).status.success());
    assert!(fake.calls().is_empty());
    let out = w.run(&["usage", "--refresh", "vm", "--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let row = |bytes: &[u8]| serde_json::from_slice::<serde_json::Value>(bytes).unwrap()["oracle"]["vm"].clone();
    let fresh = row(&out.stdout);
    assert_eq!(fresh["source"], "usage_api");
    assert_eq!(fresh["remaining"], 38.);
    assert_eq!(fresh["outside"]["ocpu_hours"], 2000.);
    assert_eq!(row(&w.run(&["usage", "--json"]).stdout), fresh);
    assert_eq!(fake.calls().len(), 2);
    fake.set(|v| v.usage = None);
    let failed = w.run(&["usage", "--refresh", "vm", "--json"]);
    assert_eq!(failed.status.code(), Some(1));
    let fallback = row(&failed.stdout);
    assert_eq!(fallback["source"], "list_price");
    assert!(fallback["remaining"].as_f64().unwrap() < 38.);
    assert_eq!(w.run(&["left", "vm", "--timeout", "2h"]).status.code(), Some(1));
    assert_eq!(fake.calls().len(), 3);
    assert!(
        fake.seen
            .lock()
            .unwrap()
            .calls
            .iter()
            .all(|(method, path)| method == "POST" && path.starts_with("/20200107/usage"))
    );
    assert_eq!(fake.state(), "RUNNING");
    assert_eq!(session(&w), Some(overdue));
    assert!(lease_log(&fake).is_empty());
}

#[test]
fn allowance_signed_pages_concurrent_left_and_failed_refresh() {
    let (w, fake, _d) = world("STOPPED", 16., &format!("budget=0.05\n{FREE}"));
    fake.set(|v| v.usage = Some(usage_rows(2999., 6000.)));
    // One 1470-second reservation is 6.53 OCPU-hours. Only the last
    // 5.53 are chargeable. Two simultaneous requests cannot use that
    // last free hour twice.
    let clients: Vec<_> = (0..5)
        .map(|_| {
            w.xt(&["left", "vm", "--timeout", "10m"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
        })
        .collect();
    for child in clients {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{} {}", text(&out.stdout), text(&out.stderr));
        assert!(text(&out.stdout).contains("free used 2999.00/3000.00"));
    }
    assert_eq!(fake.seen.lock().unwrap().bad_signatures, 0);
    assert_eq!(fake.calls().len(), 2);
    let two = w.run(&["left", "vm", "vm", "--timeout", "10m"]);
    assert_eq!(two.status.code(), Some(2), "{}", text(&two.stdout));
    let usage = w.run(&["usage", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&usage.stdout).unwrap();
    assert_eq!(json["oracle"]["vm"]["source"], "usage_api");
    assert_eq!(json["oracle"]["vm"]["estimated_charge"], 0.);
    assert_eq!(fake.calls().len(), 2, "JSON is offline");
    fake.set(|v| v.usage = None);
    let out = w.run(&["usage"]);
    assert!(text(&out.stdout).contains("list price fallback"), "{}", text(&out.stdout));
    let refused = w.run(&["run", "-t", "vm", "--paid", "always", "--timeout", "10m", "--", "echo forbidden"]);
    assert!(!refused.status.success());
    assert!(text(&refused.stderr).contains("budget"), "{}", text(&refused.stderr));
    assert!(!fake.calls().iter().any(|s| s.contains("START")));
}

#[test]
fn allowance_reconciles_before_early_refusal_and_guards_warm_session() {
    let (w, fake, _d) = world("STOPPED", 16., &format!("budget=0.05\n{FREE}"));
    fake.set(|v| v.usage = Some(usage_rows(2999., 6000.)));
    let out = w.run(&["run", "-t", "vm", "--timeout", "10m", "--", "echo once"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "once\n");
    let one = w.run(&["left", "vm", "--timeout", "10m"]);
    assert_eq!(one.status.code(), Some(1), "{}", text(&one.stdout));
    fake.set(|v| v.usage = Some(usage_rows(3010., 6020.)));
    assert!(w.run(&["usage"]).status.success());
    let refused = w.run(&["run", "-t", "vm", "--timeout", "10m", "--", "echo never"]);
    assert!(!refused.status.success());
    assert_eq!(lease_log(&fake).lines().filter(|l| l.starts_with("take ")).count(), 1);
}

#[test]
fn allowance_partial_or_malformed_usage_never_grants_credit() {
    for case in ["missing", "negative", "unit", "forecast", "unattributed"] {
        let (w, fake, _d) = world("STOPPED", 16., &format!("budget=0.05\n{FREE}"));
        let mut rows = usage_rows(1., 2.);
        match case {
            "missing" => rows.truncate(1),
            "negative" => rows[2]["computedQuantity"] = (-1).into(),
            "unit" => rows[0]["unit"] = "Hours".into(),
            "forecast" => rows[2]["isForecast"] = true.into(),
            _ => rows[0]["resourceId"] = serde_json::Value::Null,
        }
        fake.set(|v| v.usage = Some(rows));
        let left = w.run(&["left", "vm", "--timeout", "10m"]);
        assert_eq!(left.status.code(), Some(2), "{case}: {}", text(&left.stdout));
        assert!(text(&left.stdout).contains("list price fallback"), "{case}");
    }
}

#[test]
fn allowance_two_instances_cannot_reserve_the_same_free_capacity() {
    let (w, fake, _d) = world("STOPPED", 16., &format!("budget=0.05\n{FREE}"));
    let sibling = fake
        .target("budget=0.05\n")
        .replace("[targets.vm]", "[targets.sibling]")
        .replace(common::fake_oracle::INSTANCE, "ocid1.instance.oc1.test.sibling")
        .replace("ocpus = 16, memory_gbs = 32", "ocpus = 8, memory_gbs = 16");
    let cfg = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, format!("{cfg}\n{sibling}")).unwrap();
    fake.set(|v| v.usage = Some(usage_rows(2999., 6000.)));
    let left = w.run(&["left", "sibling", "--timeout", "10m"]);
    assert!(left.status.success(), "{} {}", text(&left.stdout), text(&left.stderr));
    let mut holder = w
        .xt(&["run", "-t", "vm", "--timeout", "10m", "--", "sleep 4"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    common::wait_until("first instance holds the lease", || lease_log(&fake).contains("take "));
    let left = w.run(&["left", "sibling", "--timeout", "10m"]);
    assert_eq!(left.status.code(), Some(1), "{} {}", text(&left.stdout), text(&left.stderr));
    assert!(holder.wait().unwrap().success());
    assert_eq!(fake.calls().iter().filter(|s| s.contains("START")).count(), 1);
    assert!(!fake.seen.lock().unwrap().calls.iter().any(|(_, p)| p.contains("sibling")));
}

#[test]
fn allowance_usage_on_the_same_instance_survives_a_later_local_session() {
    let (w, fake, _d) = world("STOPPED", 16., FREE);
    let mut rows = usage_rows(100., 200.);
    for row in &mut rows {
        row["resourceId"] = common::fake_oracle::INSTANCE.into();
    }
    fake.set(|v| v.usage = Some(rows));
    let out = w.run(&["left", "vm"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let report = || {
        let out = w.run(&["usage", "--json"]);
        let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        body["oracle"]["vm"].clone()
    };
    let b = report();
    assert_eq!(b["outside"]["ocpu_hours"], 100.);
    let p = w.state.join("ledger");
    let month: serde_json::Value = serde_json::from_slice(&w.run(&["usage", "--json"]).stdout).unwrap();
    let path = p.join(format!("{}.jsonl", month["month"].as_str().unwrap()));
    fs::write(&path,serde_json::json!({"run":"r","target":"vm","provider":"vm","seconds":3600,"core_seconds":57600,"gb_seconds":115200,"billed_minutes":0.1664}).to_string()+"\n").unwrap();
    let b = report();
    assert_eq!(b["usage"]["ocpu_hours"], 116.);
    assert_eq!(b["usage"]["gb_hours"], 232.);
}
