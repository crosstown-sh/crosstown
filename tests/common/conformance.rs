//! One black-box contract for an owned machine and a provider job alike.
use super::{World, text};
use std::{fs, process::Command};

fn read_target(w: &World, name: &str) -> serde_json::Value {
    // Owned workers hide unconfirmed slots. Check the actual worker lock too,
    // so two empty availability snapshots cannot count as successful cleanup.
    let target = target_row(w, name);
    let caps = &target["capabilities"];
    let target = if caps["delivery"] == "worker" && caps["trust"] == "own" {
        let probe = w.run(&["targets", "--probe", name]);
        assert!(probe.status.success(), "{}", text(&probe.stderr));
        target_row(w, name)
    } else {
        target
    };
    assert!(!target["free_slots"].as_array().unwrap().is_empty(), "{target}");
    target
}

fn target_row(w: &World, name: &str) -> serde_json::Value {
    let out = w.run(&["targets", "--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["version"], 1);
    json["targets"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap().clone()
}

pub fn check(w: &World, name: &str, runtime: &str, trust: &str, command: impl Fn(&[&str]) -> Command) {
    let config = fs::read_to_string(&w.config).unwrap();
    let section = format!("[targets.{name}]");
    fs::write(
        &w.config,
        config.replace(
            &section,
            &format!("[providers.studio]\ntags = ['pool=west','cap:parallel_exec','sdk=19.2']\n{section}\nprovider='studio'\ntags = ['runtime:vm','sdk=16.10','metal']"),
        ),
    )
    .unwrap();

    let target = read_target(w, name);
    let caps = &target["capabilities"];
    assert_eq!(target["provider"], "studio");
    assert_eq!(target["provider_tags"][0], "pool=west");
    assert_eq!(target["target_tags"], serde_json::json!(["runtime:vm", "sdk=16.10", "metal"]));
    assert!(target["tags"].as_array().unwrap().iter().any(|v| v == "metal"));
    assert_eq!(caps["trust"], trust);
    assert_eq!(caps["runtime"], runtime);
    assert!(caps["features"].as_array().unwrap().iter().any(|f| f == "dirty_tree"));
    assert_eq!(
        caps["features"].as_array().unwrap().iter().any(|f| f == "ports"),
        matches!(target["kind"].as_str(), Some("ssh" | "xtd"))
    );
    for feature in ["multi_exec", "tty", "sessions"] {
        assert_eq!(
            caps["features"].as_array().unwrap().iter().any(|f| f == feature),
            matches!(target["kind"].as_str(), Some("local" | "ssh" | "xtd")),
            "{feature}: {target}"
        );
    }
    for need in ["cap:parallel_exec", "runtime:vm", "sdk>=20", "pool=east"] {
        let out = command(&["--need", need, "--", "echo must-not-start"]).output().unwrap();
        assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
        assert!(text(&out.stderr).contains(need));
        assert!(out.stdout.is_empty());
        assert_eq!(fs::read_dir(w.state.join("runs")).unwrap().count(), 0);
    }

    fs::write(w.repo.join("a.txt"), "local edit\n").unwrap();
    let dest = w.root.join("fetched");
    let out = command(&[
        "--need",
        &format!("runtime:{runtime}"),
        "--need",
        "cap:dirty_tree",
        "--need",
        "pool=west",
        "--need",
        "sdk>=16.2",
        "--need",
        "sdk<17",
        "--need",
        "metal",
        "--dirty",
        "--fetch",
        "result.txt",
        "--out",
        dest.to_str().unwrap(),
        "--",
        "cat a.txt; printf '%s' \"$XT_TARGET\" > result.txt",
    ])
    .output()
    .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "local edit\n");
    assert_eq!(fs::read_to_string(dest.join("result.txt")).unwrap(), name);
    assert_eq!(read_target(w, name)["free_slots"], target["free_slots"]);

    let out = command(&["--dirty", "--", "echo done; exit 19"]).output().unwrap();
    assert_eq!(out.status.code(), Some(19), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "done\n");
    assert_eq!(read_target(w, name)["free_slots"], target["free_slots"]);
    let ps = text(&w.run(&["ps", "--all"]).stdout);
    let id = ps.lines().find(|l| l.contains("exit 19")).unwrap().split_whitespace().next().unwrap();
    let placement = w.run(&["logs", "--placement", id]);
    let report: serde_json::Value = serde_json::from_slice(&placement.stdout).unwrap();
    assert_eq!(report["decision"]["target"], name);
    assert!(report["candidates"][name]["tags"].as_array().unwrap().iter().any(|v| v == "pool=west"));
    assert!(text(&w.run(&["cancel", id]).stdout).contains("already ended"));
    assert_eq!(fs::read_dir(w.state.join("runs")).unwrap().count(), 2);
}

/// Returns the signed provider receipt for connector-specific checks.
pub fn result_bundle(
    w: &World,
    name: &str,
    transport: &str,
    command: impl Fn(&[&str]) -> Command,
) -> serde_json::Value {
    let before = read_target(w, name);
    let script = r#"mkdir reports
echo '<testsuite name="ci"><testcase name="build"><failure message="bad &amp; wrong">private details</failure></testcase></testsuite>' >reports/build.xml
printf 'abc' >reports/out.dat
printf xyz >other
echo running"#;
    let o = command(&[
        "--fail-on-test-failures",
        "--junit",
        "reports/**/*.xml",
        "--artifact",
        "build=reports/*.dat",
        "--fetch",
        "other",
        "--",
        script,
    ])
    .output()
    .unwrap();
    assert_eq!(o.status.code(), Some(1), "{} {}", text(&o.stderr), text(&o.stdout));
    assert_eq!(text(&o.stdout), "running\n");
    let rows: serde_json::Value = serde_json::from_slice(&w.run(&["ps", "--all", "--json"]).stdout).unwrap();
    let run = rows["runs"][0]["id"].as_str().unwrap();
    let out = w.run(&["results", run, "--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!text(&out.stdout).contains("private details"));
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["report"]["summary"]["failed"][0]["message"], "bad & wrong");
    assert_eq!(body["report"]["command_exit"], 0);
    let exported = w.run(&["record", run]);
    assert!(exported.status.success(), "{}", text(&exported.stderr));
    let record: serde_json::Value = serde_json::from_slice(&exported.stdout).unwrap();
    let r = &record["record"];
    assert_eq!(r["charge"]["run"], run);
    assert_eq!(r["results"], body["report"]);
    assert_eq!(r["exit"], 1);
    assert_eq!(r["target"], name);
    assert_eq!(r["execution"]["connector"], before["kind"]);
    assert_eq!(r["execution"]["transport"], transport);
    assert_eq!(r["execution"]["runtime"], before["capabilities"]["runtime"]);
    let file = w.root.join("exported.json");
    fs::write(&file, &exported.stdout).unwrap();
    let verified = w.run(&["verify", file.to_str().unwrap()]);
    assert!(verified.status.success(), "{}", text(&verified.stderr));
    assert_eq!(read_target(w, name)["free_slots"], before["free_slots"]);
    let dir = w.repo.join("xt-out").join(run);
    assert_eq!(fs::read(dir.join("fetched/other")).unwrap(), b"xyz");
    assert!(!dir.join("reports/build.xml").exists());
    assert!(!dir.join("fetched/reports/build.xml").exists());
    assert_eq!(fs::read(dir.join("artifacts/build/reports/out.dat")).unwrap(), b"abc");
    let out = command(&["--junit", "missing.xml", "--", "exit 29"]).output().unwrap();
    assert_eq!(out.status.code(), Some(29), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("no JUnit files"), "{}", text(&out.stderr));
    assert_eq!(read_target(w, name)["free_slots"], before["free_slots"]);
    assert_eq!(fs::read_dir(w.state.join("runs")).unwrap().count(), 2);
    r["provider"].clone()
}

pub fn machine_results(w: &World, name: &str, transport: &str) {
    result_bundle(w, name, transport, |args| {
        let mut c = w.xt(&["run", "-t", name]);
        c.args(args);
        c
    });
}
