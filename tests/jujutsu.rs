//! The optional trials use a real jj on PATH, Git and disposable transports.
//! No user configuration, keys, remote host or external CI is required.
mod common;
use common::jujutsu::{check, init, jj, setup};
use common::{World, git, text, wait_until};
use std::{
    fs,
    process::{Command, Stdio},
};

fn xt(w: &World, args: &[&str]) -> Command {
    let mut cmd = w.xt(args);
    setup(&mut cmd, w);
    cmd
}
fn success(w: &World, args: &[&str]) -> String {
    check(xt(w, args).output().unwrap())
}
fn refused(cmd: &mut Command, why: &str) {
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains(why), "{}", text(&out.stderr));
}
fn id(w: &World, rev: &str) -> String {
    jj(w, &["--ignore-working-copy", "log", "--no-graph", "-r", rev, "-T", "commit_id"])
}

#[test]
fn git_payload_never_includes_nested_jj_metadata() {
    let w = World::new("");
    let nested = w.repo.join("nested/.jj/repo/store/git");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("private"), "never transfer").unwrap();
    fs::write(w.repo.join("nested/ok"), "yes").unwrap();
    assert_eq!(check(w.run(&["run", "-t", "box", "--", "test ! -e nested/.jj && cat nested/ok"])), "yes");
    git(&w.repo, &["add", "-f", "nested/.jj"]);
    refused(&mut w.xt(&["run", "-t", "box", "--", "true"]), "repository metadata");
}
#[test]
fn missing_jj_cannot_silently_use_enclosing_git() {
    let w = World::new("");
    let sub = w.repo.join("sub");
    fs::create_dir(sub.join(".jj")).unwrap();
    refused(w.xt(&["run", "-t", "box", "--", "true"]).current_dir(&sub).env("PATH", &w.host), "check jj on PATH");
    assert!(fs::read_dir(&w.host).unwrap().next().is_none());
}

#[test]
#[ignore = "requires jj on PATH"]
fn both_backends_preserve_staged_content_relative_paths_and_history_boundary() {
    for colocated in [false, true] {
        let mut w = World::new("");
        init(&mut w, colocated);
        let parent = id(&w, "@-");
        if colocated {
            fs::write(w.repo.join("a.txt"), "staged").unwrap();
            git(&w.repo, &["add", "a.txt"]);
        }
        let index = fs::read(w.repo.join(".git/index")).ok();
        fs::write(w.repo.join("a.txt"), "edited\n").unwrap();
        fs::write(w.repo.join("sub/new"), "added\n").unwrap();
        fs::write(w.repo.join("ignored.txt"), "do not ship").unwrap();
        let run = |args: &[&str]| {
            let mut cmd = xt(&w, &["run", "-t", "box"]);
            check(cmd.current_dir(w.repo.join("sub")).args(args).output().unwrap())
        };
        let output = run(&[
            "--",
            "set -e; test ! -e ../.jj; test ! -e ../ignored.txt; cat ../a.txt new; echo $XT_COMMIT $XT_DIRTY; git rev-list --count HEAD",
        ]);
        let current = id(&w, "@");
        assert_eq!(output, format!("edited\nadded\n{current} 1\n1\n"));
        assert_eq!(
            run(&["--ref", "@-", "--", "test ! -e new && cat ../a.txt && echo $XT_COMMIT $XT_DIRTY"]),
            format!("a1\n{parent} 0\n")
        );
        assert_eq!(fs::read(w.repo.join(".git/index")).ok(), index);
        if colocated {
            assert_eq!(git(&w.repo, &["show", ":a.txt"]), "staged");
            assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), parent);
        }
        refused(&mut xt(&w, &["run", "-t", "box", "--ref", "@ | @-", "--", "true"]), "exactly one");
        refused(&mut xt(&w, &["run", "-t", "box", "--ref", &current, "--", "true"]), "working changes");
    }
}

#[test]
#[ignore = "requires jj on PATH"]
fn lease_pins_a_commit_sync_refreshes_and_unsafe_payloads_are_refused() {
    let mut w = World::new("");
    init(&mut w, false);
    fs::write(w.repo.join("a.txt"), "at grant").unwrap();
    let lease = success(&w, &["lease", "-t", "box", "--ttl", "1m"]);
    let key = lease.trim();
    fs::write(w.repo.join("a.txt"), "at sync").unwrap();
    assert_eq!(success(&w, &["exec", key, "--", "cat a.txt"]), "at grant");
    assert_eq!(success(&w, &["exec", key, "--sync", "--", "cat a.txt"]), "at sync");
    success(&w, &["release", key]);
    fs::write(w.repo.join("sub/.env.local"), "synthetic").unwrap();
    refused(&mut xt(&w, &["lease", "-t", "box"]), "look like secrets");
    fs::write(w.repo.join("huge"), vec![1; 2 * 1024 * 1024]).unwrap();
    refused(&mut xt(&w, &["run", "-t", "box", "--", "true"]), "jj status");
}

#[test]
#[ignore = "requires jj on PATH"]
fn watch_detects_a_second_edit_to_the_same_file() {
    let mut w = World::new("");
    init(&mut w, false);
    let trace = w.root.join("events");
    let script = format!("cat a.txt >> '{}'", trace.display());
    let mut watcher =
        xt(&w, &["watch", "-t", "box", "--ttl", "1m", "--", &script]).stderr(Stdio::piped()).spawn().unwrap();
    let events = || fs::read_to_string(&trace).unwrap_or_default();
    for (value, expected) in [("second\n", "a1\n"), ("third\n", "a1\nsecond\n")] {
        wait_until("jj watch run", || events() == expected || watcher.try_wait().unwrap().is_some());
        assert_eq!(events(), expected);
        fs::write(w.repo.join("a.txt"), value).unwrap();
    }
    wait_until("third run", || events() == "a1\nsecond\nthird\n");
    wait_until("lease ready", || success(&w, &["leases", "--json"]).contains("ready"));
    // SAFETY: the watcher is an unreaped child of this test.
    unsafe {
        libc::kill(watcher.id() as i32, libc::SIGINT);
    }
    let out = watcher.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out.stderr));
}

#[test]
#[ignore = "requires jj on PATH"]
fn conflict_is_not_an_ordinary_git_tree() {
    let mut w = World::new("");
    init(&mut w, false);
    fs::write(w.repo.join("a.txt"), "left\n").unwrap();
    jj(&w, &["commit", "-m", "left"]);
    let left = id(&w, "@-");
    jj(&w, &["new", "@--"]);
    fs::write(w.repo.join("a.txt"), "right\n").unwrap();
    jj(&w, &["commit", "-m", "right"]);
    jj(&w, &["new", &left, "@-"]);
    refused(&mut xt(&w, &["run", "-t", "box", "--", "true"]), "unresolved conflicts");
    assert!(fs::read_dir(&w.host).unwrap().next().is_none());
    assert_eq!(success(&w, &["run", "-t", "box", "--ref", &left, "--", "cat a.txt"]), "left\n");
}

#[test]
#[ignore = "requires jj on PATH"]
fn secondary_workspace_shards_pin_the_same_source() {
    let mut w = World::new("");
    init(&mut w, false);
    let second = w.root.join("second");
    jj(&w, &["workspace", "add", "-r", "@-", "--name", "second", second.to_str().unwrap()]);
    w.repo = second;
    fs::write(w.repo.join("a.txt"), "secondary\n").unwrap();
    let trace = w.root.join("events");
    let cmd = format!("echo \"{{shard}}/{{shards}} $XT_COMMIT $(cat a.txt)\" >> '{}'", trace.display());
    success(&w, &["run", "-t", "box", "--shard", "2", "--", &cmd]);
    let current = id(&w, "@");
    let contents = fs::read_to_string(trace).unwrap();
    let mut lines = contents.lines().collect::<Vec<_>>();
    lines.sort();
    assert_eq!(lines, [format!("1/2 {current} secondary"), format!("2/2 {current} secondary")]);
}
