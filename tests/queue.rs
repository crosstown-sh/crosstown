mod common;

use std::{
    process::Stdio,
    time::{Duration, Instant},
};

use common::{World, text};

#[test]
fn a_second_run_waits_for_the_slot() {
    let w = World::new("");
    let first = w
        .xt(&["run", "-t", "box", "--", "sleep 2; echo first"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    w.wait_for_runs("running", 1);
    let started = Instant::now();
    let second = w.run(&["run", "-t", "box", "--", "echo second"]);
    assert_eq!(second.status.code(), Some(0), "{}", text(&second.stderr));
    assert!(text(&second.stderr).contains("waiting for room on box (0 ahead)"), "{}", text(&second.stderr));
    assert!(started.elapsed() > Duration::from_millis(300));
    let first = first.wait_with_output().unwrap();
    assert_eq!(text(&first.stdout), "first\n");
}

#[test]
fn a_newer_identical_request_replaces_a_waiting_one() {
    let w = World::new("");
    let mut holder = w.xt(&["run", "-t", "box", "--", "sleep 3"]).stderr(Stdio::null()).spawn().unwrap();
    w.wait_for_runs("running", 1);
    let older = w.xt(&["run", "-t", "box", "--", "echo mine"]).stderr(Stdio::piped()).spawn().unwrap();
    w.wait_for_runs("queued", 1);
    let newer = w.run(&["run", "-t", "box", "--", "echo mine"]);
    let older = older.wait_with_output().unwrap();
    assert_eq!(older.status.code(), Some(75), "{}", text(&older.stderr));
    assert_eq!(newer.status.code(), Some(0), "{}", text(&newer.stderr));
    assert_eq!(text(&newer.stdout), "mine\n");
    assert!(text(&newer.stderr).contains("replaced the waiting run"));
    assert!(holder.wait().unwrap().success());
}

#[test]
fn a_held_target_takes_nothing_until_released() {
    let w = World::new("");
    assert!(w.run(&["hold", "box", "--reason", "bench"]).status.success());
    let waiting =
        w.xt(&["run", "-t", "box", "--", "echo ran"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    w.wait_for_runs("queued", 1);
    assert!(w.run(&["release", "box"]).status.success());
    let out = waiting.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "ran\n");
    assert!(text(&out.stderr).contains("box is held (bench)"), "{}", text(&out.stderr));
}

#[test]
fn cancel_stops_a_queued_run() {
    let w = World::new("");
    let mut holder = w.xt(&["run", "-t", "box", "--", "sleep 3"]).stderr(Stdio::null()).spawn().unwrap();
    w.wait_for_runs("running", 1);
    let queued = w.xt(&["run", "-t", "box", "--", "echo never"]).stdout(Stdio::piped()).spawn().unwrap();
    w.wait_for_runs("queued", 1);
    let ps = text(&w.run(&["ps"]).stdout);
    let id = ps.lines().find(|l| l.contains("queued")).and_then(|l| l.split_whitespace().next()).unwrap().to_string();
    let cancel = w.run(&["cancel", &id]);
    assert!(cancel.status.success(), "{}", text(&cancel.stderr));
    let out = queued.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130));
    assert_eq!(text(&out.stdout), "");
    assert!(holder.wait().unwrap().success());
}

#[test]
fn a_request_that_needs_something_else_isnt_replaced() {
    let w = World::new("");
    let mut holder = w.xt(&["run", "-t", "box", "--", "sleep 2"]).stderr(Stdio::null()).spawn().unwrap();
    w.wait_for_runs("running", 1);
    let older = w
        .xt(&["run", "-t", "box", "--need", "arch:arm64", "--", "echo mine"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    w.wait_for_runs("queued", 1);
    let newer = w.run(&["run", "-t", "box", "--", "echo mine"]);
    let older = older.wait_with_output().unwrap();
    assert_eq!(older.status.code(), Some(0), "{}", text(&older.stderr));
    assert_eq!(text(&older.stdout), "mine\n");
    assert_eq!(newer.status.code(), Some(0), "{}", text(&newer.stderr));
    assert!(!text(&newer.stderr).contains("replaced"), "{}", text(&newer.stderr));
    assert!(holder.wait().unwrap().success());
}
