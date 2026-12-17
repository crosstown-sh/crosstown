mod common;
use common::{World, text};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink};

fn ok(w: &World, args: &[&str]) -> String {
    let o = w.run(args);
    assert!(o.status.success(), "{args:?}: {}", text(&o.stderr));
    text(&o.stdout).trim().to_owned()
}
fn runs(w: &World) -> Value {
    serde_json::from_str(&ok(w, &["ps", "--all", "--json"])).unwrap()
}
fn report(w: &World, id: &str) -> Value {
    serde_json::from_str(&ok(w, &["results", id, "--json"])).unwrap()
}
const COMMAND: &str = r#"mkdir -p reports/nested dist
printf '<testsuite name="unit"><testcase name="one"/><testcase name="two"><failure message="wrong &amp; unexpected">internal trace</failure></testcase></testsuite>' >reports/a.xml
printf '<testsuite name="integration"><testcase name="three"><error><![CDATA[crash
private trace]]></error></testcase><testcase name="four"><skipped/></testcase></testsuite>' >reports/nested/b.xml
printf abc >'dist/a file.txt'
printf 'x\000y' >dist/b.bin
echo tested"#;

#[test]
fn collects_on_site_and_exports_verified_artifacts() {
    for target in ["here", "box"] {
        let w = World::new("");
        let result = w.run(&[
            "run",
            "-t",
            target,
            "--junit",
            "reports/**/*.xml",
            "--junit",
            "reports/a.xml",
            "--fail-on-test-failures",
            "--artifact",
            "coverage=dist/*",
            "--",
            "true",
        ]);
        assert_eq!(result.status.code(), Some(125), "{}", text(&result.stderr));
        let out = w.run(&[
            "run",
            "-t",
            target,
            "--junit",
            "reports/**/*.xml",
            "--junit",
            "reports/a.xml",
            "--fail-on-test-failures",
            "--artifact",
            "coverage=dist/*",
            "--",
            COMMAND,
        ]);
        assert_eq!(out.status.code(), Some(1), "{target}: {}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "tested\n");
        let rows = runs(&w);
        let id = rows["runs"][0]["id"].as_str().unwrap();
        let got = report(&w, id);
        assert_eq!(got["report"]["command_exit"], 0);
        assert_eq!(rows["runs"][0]["exit"], 1);
        assert_eq!(
            got["report"]["summary"],
            json!({
                "tests":4,"failures":1,"errors":1,"skipped":1,
                "failed":[{"name":"two","suite":"unit","kind":"failure","message":"wrong & unexpected"},
                          {"name":"three","suite":"integration","kind":"error","message":"crash"}]
            })
        );
        assert!(!got.to_string().contains("trace"));
        assert_eq!(
            got["report"]["artifacts"][0]["sha256"],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let dir = w.repo.join("xt-out").join(id).join("artifacts/coverage");
        assert_eq!(fs::read(dir.join("dist/b.bin")).unwrap(), b"x\0y");
        if target == "box" {
            assert!(!w.repo.join("reports").exists());
            assert!(w.src(1).join("reports/a.xml").is_file());
            assert!(
                !fs::read_dir(w.host.join("run")).unwrap().any(|f| f
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("results-"))
            );
        }
        assert!(ok(&w, &["results", id]).contains("unit / two"));
        assert_eq!(ok(&w, &["artifact", id, "coverage"]), dir.to_str().unwrap());
        ok(&w, &["artifact", id, "coverage", "--out", "copy"]);
        assert_eq!(fs::read(w.repo.join("copy/dist/a file.txt")).unwrap(), b"abc");
        fs::write(dir.join("dist/b.bin"), "bad").unwrap();
        let bad = w.run(&["artifact", id, "coverage", "--out", "bad"]);
        assert_eq!(bad.status.code(), Some(125));
        assert!(text(&bad.stderr).contains("digest mismatch"));
        assert!(!w.repo.join("bad").exists());
    }
}

#[test]
fn target_defaults_are_optional_and_explicit_reports_are_required() {
    let w = World::new("results=['reports/**/*.xml']");
    ok(&w, &["run", "-t", "here", "--", "true"]);
    ok(&w, &["run", "-t", "here", "--", COMMAND]);
    let rows = runs(&w);
    assert_eq!(report(&w, rows["runs"][0]["id"].as_str().unwrap())["report"]["summary"]["tests"], 4);
    let id = ok(&w, &["lease", "-t", "here"]);
    let out = w.run(&["exec", &id, "--fail-on-test-failures", "--", "exit 19"]);
    assert_eq!(out.status.code(), Some(19));
    ok(&w, &["release", &id]);
    let bad = w.run(&["run", "-t", "here", "--junit", "no.xml", "--", "true"]);
    assert_eq!(bad.status.code(), Some(125));
    assert!(text(&bad.stderr).contains("no JUnit files"));
    let bad = w.run(&["run", "-t", "here", "--junit", "broken.xml", "--", "echo '<testsuite>' >broken.xml; exit 37"]);
    assert_eq!(bad.status.code(), Some(37));
    assert!(text(&bad.stderr).contains("invalid JUnit"));
}

#[test]
fn rejects_unsafe_patterns_symlinks_and_over_budget_outputs() {
    let w = World::new("");
    for (flag, path) in [
        ("--junit", "../x"),
        ("--artifact", "../bad=x"),
        ("--artifact", "x=/etc/passwd"),
        ("--artifact", "x=.git/index"),
    ] {
        assert_eq!(w.run(&["run", "-t", "here", flag, path, "--", "touch wrong"]).status.code(), Some(125));
    }
    assert!(!w.repo.join("wrong").exists());
    symlink(w.repo.join("a.txt"), w.repo.join("link")).unwrap();
    fs::File::create(w.repo.join("large")).unwrap().set_len(129 << 20).unwrap();
    for path in ["link", "large"] {
        let out = w.run(&[
            "run",
            "-t",
            "here",
            "--artifact",
            "a=a.txt",
            "--artifact",
            &format!("b={path}"),
            "--out",
            "saved",
            "--",
            "true",
        ]);
        assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
        assert!(!w.repo.join("saved/artifacts").exists());
    }
}

#[test]
fn result_access_respects_the_original_principal() {
    let w = World::new("");
    let key = common::agent(&w, &["here"], 0);
    ok(&w, &["run", "-t", "here", "--junit", "reports/**/*.xml", "--artifact", "dist=dist/*", "--", COMMAND]);
    let rows = runs(&w);
    let id = rows["runs"][0]["id"].as_str().unwrap();
    for args in [&["results", id][..], &["artifact", id, "dist"]] {
        let o = w.xt(args).env("XT_KEY", &key).output().unwrap();
        assert_eq!(o.status.code(), Some(125));
        assert!(text(&o.stderr).contains("another principal"));
    }
}

#[test]
fn record_is_final_and_verification_checks_the_signer_and_content() {
    let w = World::new("");
    let o = w
        .xt(&[
            "run",
            "-t",
            "box",
            "--junit",
            "reports/**/*.xml",
            "--artifact",
            "dist=dist/*",
            "--env",
            "TRACE",
            "--",
            COMMAND,
        ])
        .env("TRACE", "fixture-secret-not-for-export")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let rows = runs(&w);
    let id = rows["runs"][0]["id"].as_str().unwrap();
    let record = ok(&w, &["record", id]);
    assert!(!record.contains("fixture-secret-not-for-export"));
    assert!(!record.contains("artifact_root"));
    let value: Value = serde_json::from_str(&record).unwrap();
    let payload = &value["record"];
    assert_eq!(payload["exit"], 0);
    assert_eq!(payload["execution"]["transport"], "ssh");
    assert_eq!(payload["execution"]["runtime"], "host");
    assert!(payload["payload"].is_string());
    assert_eq!(payload["charge"]["run"], id);
    assert_eq!(payload["charge"]["usd_micros"], 0);
    assert_eq!(payload["results"]["summary"]["tests"], 4);
    assert!(payload["placement"]["candidates"]["box"].is_object());
    let path = w.root.join("record.json");
    let file = path.to_str().unwrap();
    fs::write(&path, &record).unwrap();
    assert!(ok(&w, &["verify", file]).contains("local copy"));
    let other = World::new("");
    assert!(!other.run(&["verify", file]).status.success());
    let key = value["signer"].as_str().unwrap();
    assert!(ok(&other, &["verify", file, "--key", key, "--json"]).contains("pinned key"));
    assert!(!other.run(&["verify", file, "--key", &"00".repeat(32)]).status.success());
    for (from, to) in [(r#""exit":0"#, r#""exit":1"#), ("ba7816bf8f01", "aa7816bf8f01"), (key, &"aa".repeat(32))] {
        let bad = record.replacen(from, to, 1);
        assert_ne!(bad, record);
        fs::write(&path, bad).unwrap();
        assert_eq!(w.run(&["verify", file]).status.code(), Some(125));
    }
    fs::write(w.state.join("runs").join(id).join("results.json"), b"{}").unwrap();
    assert_eq!(ok(&w, &["record", id]), record);
    fs::write(w.state.join("runs").join(id).join("record.json"), b"{}").unwrap();
    assert!(!w.run(&["record", id]).status.success());
}

#[test]
fn fetch_cannot_overwrite_an_artifact_and_changed_manifests_are_refused() {
    let w = World::new("");
    ok(
        &w,
        &[
            "run",
            "-t",
            "here",
            "--out",
            "xt-out",
            "--artifact",
            "src=a.txt",
            "--fetch",
            "artifacts/src/a.txt",
            "--",
            "mkdir -p artifacts/src && echo other >artifacts/src/a.txt",
        ],
    );
    assert_eq!(fs::read_to_string(w.repo.join("xt-out/artifacts/src/a.txt")).unwrap(), "a1\n");
    assert_eq!(fs::read_to_string(w.repo.join("xt-out/fetched/artifacts/src/a.txt")).unwrap(), "other\n");
    let rows = runs(&w);
    let id = rows["runs"][0]["id"].as_str().unwrap();
    let mut data = report(&w, id);
    data["report"]["artifacts"][0]["bytes"] = 0.into();
    fs::write(w.state.join("runs").join(id).join("results.json"), data.to_string()).unwrap();
    let out = w.run(&["artifact", id, "src"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("differ from signed record"), "{}", text(&out.stderr));
}
