mod common;
use common::{World, git, text};
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    process::Stdio,
};

fn receipts(w: &World) -> Vec<Value> {
    fs::read_dir(w.state.join("runs"))
        .unwrap()
        .flatten()
        .map(|e| {
            let b = fs::read(e.path().join("record.json")).unwrap();
            serde_json::from_slice::<Value>(&b).unwrap()["record"].take()
        })
        .collect()
}

#[test]
fn standalone_inputs_match_locally_and_over_ssh_and_return_only_requested_results() {
    let w = World::new("");
    let dir = w.root.join("no repo");
    fs::create_dir_all(dir.join("in/sub")).unwrap();
    fs::write(dir.join("script"), "#!/bin/sh\ncat 'in/sub/a b.dat'\n").unwrap();
    fs::set_permissions(dir.join("script"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("in/sub/a b.dat"), [0, 42, 255, 10]).unwrap();
    fs::write(dir.join("in/.env"), "local secret").unwrap();
    fs::write(dir.join("unrelated"), "unrelated").unwrap();
    for target in ["here", "box"] {
        let out = w.root.join(target);
        let run = w
            .xt(&[
                "run",
                "-t",
                target,
                "--files",
                "script",
                "--files",
                "in/",
                "--files",
                "in/**/*.dat",
                "--fetch",
                "result",
                "--out",
                out.to_str().unwrap(),
                "--",
                r#"test -z "$XT_COMMIT" && test "$XT_DIRTY" = 1 && test ! -e unrelated && test ! -e in/.env &&
            ./script >result && echo changed >script && echo "$XT_WORKSPACE""#,
            ])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(run.status.success(), "{target} {}", text(&run.stderr));
        assert_eq!(text(&run.stdout), "files-no-repo\n");
        assert_eq!(fs::read(out.join("result")).unwrap(), [0, 42, 255, 10]);
        assert!(fs::read_to_string(dir.join("script")).unwrap().starts_with("#!"));
        assert!(!dir.join("result").exists());
        assert!(!dir.join(".git").exists());
    }
    let records = receipts(&w);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["payload"], records[1]["payload"]);
    for r in records {
        assert!(r["payload"].is_string() && r["commit"].is_null());
        assert_eq!(r["files"]["count"], 2);
        assert_eq!(r["files"]["bytes"], fs::metadata(dir.join("script")).unwrap().len() + 4);
        assert_eq!(r["dirty"], true);
    }
}

#[test]
fn glob_is_relative_to_the_calling_directory_and_ignores_no_explicit_file() {
    let w = World::new("");
    let dir = w.repo.join("sub");
    fs::create_dir_all(dir.join("docs")).unwrap();
    fs::write(dir.join("docs/guide.txt"), "kept\n").unwrap();
    fs::write(dir.join("ignored.txt"), "ignored\n").unwrap();
    fs::write(dir.join(".example"), "hidden\n").unwrap();
    fs::write(dir.join("other.rs"), "never sent\n").unwrap();
    fs::write(dir.join("docs/.private.txt"), "private\n").unwrap();
    let index = fs::read(w.repo.join(".git/index")).unwrap();
    let out = w
        .xt(&["run", "-t", "box", "--files", "./**/*.txt", "--files", ".example", "--", "git ls-files"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), ".example\ndocs/guide.txt\nignored.txt\ns.txt\n");
    assert_eq!(fs::read(w.repo.join(".git/index")).unwrap(), index);
    assert_eq!(git(&w.host.join("files-sub/s1/src"), &["rev-list", "--count", "HEAD"]), "1");
}

#[test]
fn selection_never_silently_falls_back_to_sending_the_tree() {
    let w = World::new("");
    fs::write(w.repo.join(".env"), "unrelated secret").unwrap();
    fs::write(w.repo.join("sub/client.key"), "private key").unwrap();
    symlink(w.root.join("targets.toml"), w.repo.join("sym")).unwrap();
    symlink(w.root.clone(), w.repo.join("outside")).unwrap();
    for selection in [
        "",
        "..",
        "./../targets.toml",
        "/etc/passwd",
        ".git/config",
        ".JJ/repo",
        "missing",
        "a.txt/",
        "no-*.txt",
        "sym",
        "outside/targets.toml",
        "outside/**",
        ".env",
        "sub",
        "sub/**",
        "sub/*.key",
    ] {
        let out = w.run(&["run", "-t", "box", "--files", "a.txt", "--files", selection, "--", "true"]);
        assert!(!out.status.success(), "unexpectedly ran {selection:?}");
        assert!(!text(&out.stderr).contains("unrelated secret"));
    }
    assert_eq!(fs::read_dir(&w.host).unwrap().count(), 0);
}

#[test]
fn conflicting_modes_and_committed_targets_are_rejected() {
    let w = World::new(
        "[targets.clean]\nkind='ssh'\nhost='unused.invalid'\nwork_dir='/work'\ntree='committed'\n[targets.extra]\nkind='ssh'\nhost='unused.invalid'\nwork_dir='/work'\noverlay={other='test'}",
    );
    for other in ["--dirty=tracked", "--ref=HEAD", "--keep=build", "--input=run"] {
        let out = w.run(&["run", "-t", "here", "--files", "a.txt", other, "--", "touch bad"]);
        assert!(!out.status.success() && text(&out.stderr).contains("--files"), "{}", text(&out.stderr));
    }
    for (target, why) in [("clean", "committed"), ("extra", "overlay")] {
        let out = w.run(&["run", "-t", target, "--files", "a.txt", "--", "true"]);
        assert!(!out.status.success() && text(&out.stderr).contains(why), "{}", text(&out.stderr));
    }
    assert!(!w.repo.join("bad").exists());
}

#[test]
fn queued_files_are_frozen_and_local_shards_have_independent_copies() {
    let w = World::new("");
    assert!(w.run(&["hold", "here"]).status.success());
    let child = w
        .xt(&[
            "run",
            "-t",
            "here",
            "--shard",
            "3",
            "--files",
            "a.txt",
            "--",
            r#"test "$(cat a.txt)" = a1 && test ! -f c.txt && echo '{shard}/{shards}' >a.txt"#,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    w.wait_for_runs("queued", 3);
    fs::write(w.repo.join("a.txt"), "new\n").unwrap();
    assert!(w.run(&["release", "here"]).status.success());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let records = receipts(&w);
    assert_eq!(records.len(), 4);
    assert!(
        records
            .iter()
            .all(|r| r["files"]["count"] == 1 && r["payload"].is_string() && r["payload"] == records[0]["payload"])
    );
    assert_eq!(fs::read_to_string(w.repo.join("a.txt")).unwrap(), "new\n");
}

#[test]
fn copies_more_than_a_report_limit_and_preserves_odd_names() {
    let w = World::new("");
    for i in 0..150 {
        fs::write(w.repo.join(format!("sub/{i}.rs")), i.to_string()).unwrap();
    }
    fs::write(w.repo.join("-option"), "x").unwrap();
    fs::write(w.repo.join("quote \"'"), "y").unwrap();
    let out = w.run(&[
        "run",
        "-t",
        "box",
        "--files",
        "sub/*.rs",
        "--files=-option",
        "--files",
        "quote \"'",
        "--",
        "test -f ./-option && test -f \"quote \\\"'\" && git ls-files | wc -l",
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), "152");
}
