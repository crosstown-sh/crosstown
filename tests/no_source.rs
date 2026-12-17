mod common;
use common::{World, text};
use serde_json::Value;
use std::fs;

fn ok(w: &World, args: &[&str]) -> String {
    let o = w.run(args);
    assert!(o.status.success(), "{args:?}: {}", text(&o.stderr));
    text(&o.stdout).trim().into()
}

#[test]
fn native_worker_requires_an_explicit_mode_and_rejects_mixed_requests() {
    use serde_json::json;
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let w = World::new("");
    fs::create_dir_all(w.host.join("run")).unwrap();
    for (field, value) in [
        ("no_source", json!(false)),
        ("directory", json!("sub")),
        ("commit", json!("a".repeat(40))),
        ("reuse", json!(true)),
        ("cache_key", json!("b".repeat(64))),
    ] {
        let mut req = json!({"commit":"","directory":"","no_source":true,"env":"","setup":"","command":"touch bad"});
        req[field] = value;
        let mut child = Command::new(env!("CARGO_BIN_EXE_xtd"))
            .args(["1", "run"])
            .arg(&w.host)
            .args(["demo", "1", "example"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut body = serde_json::to_vec(&req).unwrap();
        body.push(0);
        child.stdin.take().unwrap().write_all(&body).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(125));
        let reason = if field == "no_source" { "invalid commit" } else { "invalid no-source request" };
        assert!(text(&out.stderr).contains(reason), "{field}: {}", text(&out.stderr));
        assert!(!w.host.join("demo").exists());
    }
}

#[test]
fn cancelling_a_command_preserves_prior_files_and_releases_the_slot() {
    use std::process::Stdio;
    let w = World::new("");
    let mut child = w
        .xt(&["run", "-t", "box", "--no-source", "--", r#"echo "$XT_RUN" > running && sleep 30"#])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let marker = w.host.join("machine/s1/machine/running");
    common::wait_until("worker start", || fs::read_to_string(&marker).is_ok_and(|s| !s.trim().is_empty()));
    let id = fs::read_to_string(&marker).unwrap();
    ok(&w, &["cancel", id.trim()]);
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert_eq!(ok(&w, &["run", "-t", "box", "--no-source", "--", "cat running"]), id.trim());
}

#[test]
fn skips_discovery_uses_machine_files_and_records_the_mode() {
    let w = World::new("");
    let dir = w.root.join("plain");
    fs::create_dir_all(dir.join(".jj")).unwrap();
    fs::write(dir.join("origin"), "local").unwrap();
    let machine = w.host.join("machine/s1/machine");
    fs::create_dir_all(&machine).unwrap();
    fs::write(machine.join("origin"), "worker").unwrap();
    for (target, origin) in [("here", "local"), ("box", "worker")] {
        let o = w
            .xt(&[
                "run",
                "-t",
                target,
                "--no-source",
                "--need",
                "cap:no_source",
                "--",
                r#"test -z "$XT_COMMIT" && test "$XT_DIRTY" = 0 && test ! -e .git && cat origin"#,
            ])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(o.status.success(), "{target} {}", text(&o.stderr));
        assert_eq!(text(&o.stdout), origin);
    }
    assert!(!w.host.join("machine.git").exists());
    assert!(!machine.parent().unwrap().join("src").exists());
    let mut count = 0;
    for e in fs::read_dir(w.state.join("runs")).unwrap().flatten() {
        let record: Value = serde_json::from_slice(&fs::read(e.path().join("record.json")).unwrap()).unwrap();
        let r = &record["record"];
        assert_eq!(r["no_source"], true);
        assert_eq!(r["workspace"], "machine");
        assert_eq!(r["dirty"], false);
        for key in ["commit", "payload", "files"] {
            assert!(r[key].is_null());
        }
        count += 1;
    }
    assert_eq!(count, 2);
}

#[test]
fn setup_fetch_artifacts_and_checkouts_stay_separate() {
    let w = World::new("");
    fs::write(
        &w.config,
        fs::read_to_string(&w.config).unwrap().replace("[targets.box]", "[targets.box]\nsetup='echo ready > boot'"),
    )
    .unwrap();
    let machine = ["run", "-t", "box", "--no-source", "--workspace", "app"];
    ok(
        &w,
        &[
            &machine[..],
            &[
                "--artifact",
                "log=output",
                "--fetch",
                "output",
                "--out",
                "saved",
                "--",
                "test ! -e a.txt && cat boot > output",
            ],
        ]
        .concat(),
    );
    for file in ["saved/fetched/output", "saved/artifacts/log/output"] {
        assert_eq!(fs::read_to_string(w.repo.join(file)).unwrap(), "ready\n");
    }
    assert!(!w.host.join("app.git").exists());
    ok(&w, &["run", "-t", "box", "--", "test -f a.txt && test ! -e output && echo untouched > keep"]);
    assert_eq!(ok(&w, &[&machine[..], &["--", "test ! -e a.txt && cat output"]].concat()), "ready");
    assert_eq!(fs::read_to_string(w.src(1).join("keep")).unwrap(), "untouched\n");
}

#[test]
fn commands_inherit_the_lease_and_cannot_switch_to_sync() {
    for name in ["box", "here"] {
        let w = World::new("");
        let id = ok(&w, &["lease", "--no-source", "-t", name, "--workspace", "bench"]);
        ok(&w, &["exec", &id, "--", "echo held > held"]);
        let o = w.run(&["exec", &id, "--sync", "--", "echo overwrite > held"]);
        assert!(!o.status.success() && text(&o.stderr).contains("--no-source"), "{}", text(&o.stderr));
        assert_eq!(ok(&w, &["exec", &id, "--", "cat held"]), "held");
        ok(&w, &["release", &id]);
        assert!(!w.host.join("bench.git").exists());
    }
}

#[test]
fn refuses_conflicting_inputs_and_tree_only_connectors() {
    let w = World::new(
        "[targets.ci]\nkind='github'\nrepo='demo/fixture'\nruns_on='ubuntu-latest'\nauto=false\ntags=['no_source']",
    );
    for flags in
        [&["--files", "a.txt"][..], &["--ref", "HEAD"], &["--input", "bad"], &["--keep", "a.txt"], &["--dirty"]]
    {
        let o = w.run(&[&["run", "--no-source", "-t", "box"], flags, &["--", "true"]].concat());
        assert_eq!(o.status.code(), Some(2), "{}", text(&o.stderr));
        assert!(text(&o.stderr).contains("--no-source"));
    }
    for (args, reason) in [
        (&["run", "--no-source", "-t", "ci", "--", "true"][..], "requires a source tree"),
        (&["run", "--no-source", "-t", "box", "--need", "project-tools", "--", "true"], "project-tools"),
        (&["watch", "--no-source", "-t", "here", "--", "true"], "watch requires source"),
    ] {
        let o = w.run(args);
        assert!(!o.status.success() && text(&o.stderr).contains(reason), "{args:?}: {}", text(&o.stderr));
    }
    assert!(!w.host.join("helpers").exists());
}

#[test]
fn shards_use_existing_files_and_timeout_releases_worker() {
    let w = World::new("");
    ok(
        &w,
        &[
            "run",
            "-t",
            "box",
            "--no-source",
            "--shard",
            "2",
            "--",
            r#"test ! -e a.txt && echo "$XT_SHARD/$XT_SHARDS" > part-{shard}-{shards}"#,
        ],
    );
    for i in 1..=2 {
        assert_eq!(
            fs::read_to_string(w.host.join(format!("machine/s1/machine/part-{i}-2"))).unwrap(),
            format!("{i}/2\n")
        );
    }
    let timed = w.run(&["run", "-t", "box", "--no-source", "--timeout", "2s", "--", "sleep 20"]);
    assert_eq!(timed.status.code(), Some(124), "{}", text(&timed.stderr));
    ok(&w, &["run", "-t", "box", "--no-source", "--", "true"]);
    assert!(!w.host.join("machine.git").exists());
}
