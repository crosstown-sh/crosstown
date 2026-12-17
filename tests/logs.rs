mod common;
use common::{World, text};
use serde_json::{Value, json};
use std::{fs, process::Stdio};

fn saved(w: &World, bytes: &[u8]) -> String {
    let run = w.run(&["run", "-t", "here", "--", "echo \"$XT_RUN\""]);
    assert!(run.status.success(), "{run:?}");
    let id = text(&run.stdout).trim().to_string();
    fs::write(w.state.join("runs").join(&id).join("log"), bytes).unwrap();
    id
}
fn query(w: &World, args: &[&str]) -> Vec<Value> {
    let out = w.run(&[&["logs", "--json"][..], args].concat());
    assert!(out.status.success(), "{out:?}");
    text(&out.stdout).lines().map(|s| serde_json::from_str(s).unwrap()).collect()
}
#[test]
fn tail_preserves_raw_bytes_and_json_cursors_resume_without_overlap() {
    let w = World::new("");
    for bytes in [&b"hi\n\nabc\r\nlast"[..], b"hi\n\nabc\r\nlast\n", b"\n", b"", b"x\xff\nxy"] {
        let id = saved(&w, bytes);
        let lines: Vec<_> = bytes.split_inclusive(|c| *c == b'\n').collect();
        for n in [0, 1, 2, 5] {
            let out = w.run(&["logs", &id, "-n", &n.to_string()]);
            assert!(out.status.success(), "{out:?}");
            assert_eq!(out.stdout, lines[lines.len().saturating_sub(n)..].concat());
        }
        let page = query(&w, &[&id, "--limit", "1"]);
        if let Some(first) = page.first() {
            let offset = first["next"].as_u64().unwrap();
            assert_eq!(w.run(&["logs", &id, "--from", &offset.to_string()]).stdout, bytes[offset as usize..]);
        }
        assert!(!w.run(&["logs", &id, "--from", "99999"]).status.success());
    }
}

#[test]
fn literal_matches_survive_large_lines_and_context_is_not_duplicated() {
    let w = World::new("");
    let mut bytes = vec![b'x'; 16384 * 5 - 2];
    bytes.extend_from_slice(b"ERR[o]R\nmiddle\nerr[o]r\nnext\nunrelated\n");
    let id = saved(&w, &bytes);
    let rows = query(&w, &[&id, "-i", "--grep", "err[o]r", "-C", "1"]);
    assert_eq!(rows.len(), 4);
    assert!(rows[0]["text"].as_str().unwrap().contains("ERR[o]R"));
    assert_eq!(rows[0]["truncated"], true);
    assert_eq!(rows[1]["text"], "middle");
    assert_eq!(rows[1]["matched"], false);
    assert_eq!(rows[1]["offset"], rows[0]["next"]);
    assert_eq!(rows[2]["matched"], true);
    assert_eq!(rows[3]["text"], "next");
    assert!(query(&w, &[&id, "--search", "err[o]r", "--tail", "2"]).is_empty());
    assert_eq!(query(&w, &[&id, "--search", "err[o]r", "-i", "--limit", "1"]).len(), 1);
    let other = saved(&w, b"ERR[o]R\n");
    let rows = query(&w, &["--recent", "10", "--search", "ERR[o]R"]);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| r["run"] == other));
    assert!(rows.iter().any(|r| r["run"] == id));
    for invalid in [
        &["logs", &id, "--recent", "1", "--search", "x"][..],
        &["logs", "--recent", "3"],
        &["logs", &id, "--context", "2"],
        &["logs", &id, "--from", "0", "-n", "2"],
        &["logs", &id, "--placement", "--json"],
    ] {
        assert!(!w.run(invalid).status.success(), "{invalid:?}");
    }
    let path = w.state.join("runs").join(&id).join("log");
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&w.config, &path).unwrap();
    let out = w.run(&["logs", &id, "--search", "targets"]);
    assert!(!out.status.success() && out.stdout.is_empty());
}

#[test]
fn recent_filters_before_counting_and_context_respects_both_limits() {
    let w = World::new("");
    let older = saved(&w, b"fail older\n");
    let current = saved(&w, b"before\nfail first\nfail context\nfail third\n");
    for (target, workspace) in [("here", "elsewhere"), ("box", "app")] {
        let run = w.run(&["run", "-t", target, "--workspace", workspace, "--", "echo fail other"]);
        assert!(run.status.success(), "{}", text(&run.stderr));
    }
    let args = ["--workspace", "app", "-t", "here", "-s", "fail", "--first-per-run"];
    let rows = query(&w, &[&args[..], &["--recent", "1", "-C", "1"]].concat());
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r["run"] == current));
    assert_eq!(rows[0]["text"], "before");
    assert_eq!(rows[1]["text"], "fail first");
    assert_eq!(rows[1]["matched"], true);
    assert_eq!(rows[2]["text"], "fail context");
    assert_eq!(rows[2]["matched"], false);
    let all = query(&w, &[&args[..], &["--recent", "10"]].concat());
    assert_eq!(all.len(), 2);
    assert_eq!(all[0]["run"], current);
    assert_eq!(all[1]["run"], older);
    assert_eq!(query(&w, &[&args[..], &["--recent", "10", "--limit", "1"]].concat()), all[..1]);
    let limited = query(&w, &[&current, "-s", "fail", "--limit", "1", "-C", "1"]);
    assert_eq!(limited, rows);
    for flag in [&["--target", "here"][..], &["--workspace", "app"], &["--first-per-run"]] {
        let out = w.run(&[&["logs", &current, "-s", "fail"][..], flag].concat());
        assert!(!out.status.success() && out.stdout.is_empty(), "{flag:?} {out:?}");
    }
}

#[test]
fn shared_logs_refuse_invalid_references_and_different_principals() {
    let w = World::new("");
    let parent = saved(&w, b"sensitive output");
    let caller = saved(&w, b"");
    let path = w.state.join("runs").join(&caller).join("meta.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let denied = |record: &Value| {
        fs::write(&path, serde_json::to_vec(record).unwrap()).unwrap();
        let out = w.run(&["logs", &caller]);
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    };
    record["joined_to"] = json!("../../other");
    denied(&record);
    record["joined_to"] = json!(caller);
    denied(&record);
    record["joined_to"] = json!(parent);
    record["demand"]["principal"] = json!({"name":"other","issuer":"test","key":"test"});
    denied(&record);
    record["demand"]["principal"] = Value::Null;
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    assert_eq!(w.run(&["logs", &caller]).stdout, b"sensitive output");
}

#[test]
fn follow_emits_a_match_split_across_appends_and_a_final_unterminated_line() {
    let w = World::new("");
    let gate = w.root.join("gate");
    fs::write(&gate, "").unwrap();
    let mut job = w
        .xt(&[
            "run",
            "-t",
            "here",
            "--timeout",
            "15s",
            "--",
            r#"printf 'old\nFA'; while test -e "$GATE"; do sleep .05; done; printf 'IL\nFAIL last'"#,
        ])
        .env("GATE", &gate)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    w.wait_for_runs("running", 1);
    let ps: Value = serde_json::from_slice(&w.run(&["ps", "--json"]).stdout).unwrap();
    let id = ps["runs"][0]["id"].as_str().unwrap();
    let path = w.state.join("runs").join(id).join("log");
    common::wait_until("initial fragment", || fs::read(&path).is_ok_and(|s| s.ends_with(b"FA")));
    let child =
        w.xt(&["logs", id, "-n", "1", "-f", "--search", "FAIL", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(350));
    fs::remove_file(gate).unwrap();
    assert!(job.wait().unwrap().success());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let rows: Vec<Value> = text(&out.stdout).lines().map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(json!(rows.iter().map(|r| &r["text"]).collect::<Vec<_>>()), json!(["FAIL", "FAIL last"]));
}

#[test]
fn recent_tails_keep_run_boundaries_and_filter_failures_before_counting() {
    let w = World::new("");
    let fail = |workspace: &str| {
        let result = w.run(&["run", "-t", "here", "--workspace", workspace, "--", "echo \"$XT_RUN\"; exit 9"]);
        assert_eq!(result.status.code(), Some(9));
        let id = text(&result.stdout).trim().to_string();
        fs::write(w.state.join("runs").join(&id).join("log"), b"before\nbroken\nlast").unwrap();
        id
    };
    let old = fail("project");
    let current = fail("project");
    let other = fail("other");
    let passed = saved(&w, b"not broken\nsuccess");
    let args = ["--recent", "1", "--failed", "--workspace", "project", "--tail", "2"];
    let rows = query(&w, &args);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["run"] == current));
    assert_eq!(rows[0]["text"], "broken");
    assert_eq!(rows[1]["text"], "last");
    assert_eq!(rows[1]["offset"], rows[0]["next"]);
    assert_eq!(rows[1]["next"], 18);
    let plain = w.run(&["logs", "--recent", "2", "--failed", "--workspace", "project", "-n", "1"]);
    assert!(plain.status.success());
    assert_eq!(text(&plain.stdout), format!("{current} last\n{old} last\n"));
    let last = query(&w, &["--recent", "1", "--tail", "1"]);
    assert_eq!(last[0]["run"], passed);
    let issues = query(&w, &["--recent", "3", "--failed", "--search", "broken", "--limit", "2"]);
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0]["run"], other);
    assert_eq!(issues[1]["run"], current);
    assert!(query(&w, &[&args[..], &["--search", "before"]].concat()).is_empty());
    for bad in [
        &["logs", &current, "--failed"][..],
        &["logs", "--recent", "1", "--failed"],
        &["logs", "--recent", "1", "-n", "1", "--first-per-run"],
        &["logs", "--recent", "1", "-n", "1", "--follow"],
    ] {
        assert!(!w.run(bad).status.success(), "{bad:?}");
    }
}
