mod common;
use common::{World, text};
use std::fs;

#[test]
fn agents_need_an_explicit_grant_even_for_an_innocuous_name() {
    let w = World::new("[targets.private]\nkind='local'\nsecrets=['NOTE']\nslots=1");
    let key = common::agent(&w, &["here", "private"], 0);
    for args in [
        &["run", "-t", "here", "--secret", "NOTE", "--", "touch bad"][..],
        &["run", "-t", "private", "--", "touch bad"],
        &["lease", "-t", "private"],
        &["watch", "-t", "here", "--secret", "NOTE", "--", "touch bad"],
        &["secret", "remove", "XT_KEY"],
    ] {
        let out = w.xt(args).env("XT_KEY", &key).output().unwrap();
        assert_eq!(out.status.code(), Some(125), "{args:?} {}", text(&out.stderr));
        let e = text(&out.stderr);
        assert!(e.contains("no grant") || e.contains("no eligible") || e.contains("member credential"), "{e}");
    }
    assert!(!w.repo.join("bad").exists());
}

#[test]
fn rejects_unsafe_delivery_before_lookup_or_dispatch() {
    let w = World::new("");
    for (args, why) in [
        (&["run", "--secret", "NOTE", "--", "touch bad"][..], "explicit -t"),
        (&["run", "-t", "here", "--secret", "PATH", "--", "touch bad"], "reserved"),
        (&["secret", "set", "EXAMPLE"], "1 to 16384"),
        (&["secret", "remove", "XT_KEY"], "reserved"),
    ] {
        let out = w.run(args);
        assert_eq!(out.status.code(), Some(125));
        assert!(text(&out.stderr).contains(why), "{}", text(&out.stderr));
    }
    fs::write(w.repo.join(".env"), "dummy fixture").unwrap();
    for flags in [&["--dirty"][..], &["--secret", "NOTE"]] {
        let mut args = vec!["run", "-t", "box"];
        args.extend_from_slice(flags);
        args.extend(["--", "touch bad"]);
        let out = w.run(&args);
        assert_eq!(out.status.code(), Some(125));
        assert!(text(&out.stderr).contains(".env"), "{}", text(&out.stderr));
    }
    assert!(!w.repo.join("bad").exists());
    assert_eq!(fs::read_dir(&w.host).unwrap().count(), 0);
}

#[test]
fn pasted_assignment_is_never_returned_in_an_error() {
    let w = World::new("");
    let out = w.run(&["run", "-t", "here", "--secret", "NAME=fixture-value", "--", "touch marker"]);
    assert_eq!(out.status.code(), Some(125));
    assert!(!text(&out.stderr).contains("fixture-value"));
    assert!(!w.repo.join("marker").exists());
}

#[test]
fn keychain_names_do_not_travel_in_ci_dispatches_or_terminals() {
    let w = World::new("[targets.ci]\nkind='github'\nrepo='org/runs'\nruns_on='ubuntu-latest'\nslots=1");
    let out = w.run(&["run", "-t", "ci", "--secret", "NOTE", "--", "true"]);
    assert!(text(&out.stderr).contains("require an owned"), "{}", text(&out.stderr));
    let lease = w.run(&["lease", "-t", "here"]);
    assert!(lease.status.success(), "{}", text(&lease.stderr));
    let id = text(&lease.stdout);
    let out = w.run(&["exec", id.trim(), "--tty", "--secret", "NOTE", "--", "true"]);
    assert!(text(&out.stderr).contains("interactive"), "{}", text(&out.stderr));
    assert!(w.run(&["release", id.trim()]).status.success());
}
