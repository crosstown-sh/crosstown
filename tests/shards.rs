mod common;
use common::{World, text, wait_until};
use serde_json::Value;
use std::{fs, process::Stdio};

fn json(w: &World, args: &[&str]) -> Value {
    let o = w.run(args);
    assert!(o.status.success(), "{args:?} {}", text(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}
fn rows(w: &World) -> Vec<Value> {
    let mut v = json(w, &["ps", "--all", "--json"])["runs"].as_array().unwrap().clone();
    v.sort_by_key(|r| r["shard"]["index"].as_u64().unwrap());
    v
}
fn parallel() -> World {
    World::new("[targets.multi]\nkind=\"local\"\nslots=3\nauto=false\n")
}

#[test]
fn places_parts_concurrently_and_merges_results_in_partition_order() {
    let w = parallel();
    let key = common::agent(&w, &["multi"], 0);
    let cmd = r#"test -z "$XT_KEY" && test "$XT_SHARD/$XT_SHARDS" = '{shard}/{shards}' || exit 91
echo "$XT_SLOT" >seen-{shard}
for i in {1..200}; do test -f seen-1 && test -f seen-2 && test -f seen-3 && break; sleep .03; done
test -f seen-1 && test -f seen-2 && test -f seen-3 || exit 92
echo '<testsuite name="tests"><testcase name="p{shard}"><failure message="bad"/></testcase><testcase name="ok"/></testsuite>' >j-{shard}.xml
if test {shard} = 2; then exit 7; fi"#;
    let o = w
        .xt(&[
            "run",
            "-t",
            "multi",
            "--shard",
            "3",
            "--junit",
            "j-{shard}.xml",
            "--fail-on-test-failures",
            "--artifact",
            "data=seen-{shard}",
            "--out",
            "xt-out",
            "--",
            cmd,
        ])
        .env("XT_KEY", key)
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(7), "{}", text(&o.stderr));
    let r = rows(&w);
    assert_eq!(r.len(), 4);
    let group = r[0]["id"].as_str().unwrap();
    let got = json(&w, &["results", group, "--json"]);
    let report = &got["report"];
    assert_eq!(report["command_exit"], 7);
    assert_eq!(report["summary"]["tests"], 6);
    assert_eq!(report["summary"]["failures"], 3);
    let mut slots = vec![];
    for (i, m) in r.iter().enumerate() {
        assert_eq!(m["shard"]["group"], group);
        assert_eq!(m["agent"], true);
        if i == 0 {
            continue;
        }
        let part = &report["shards"][i - 1];
        assert_eq!(part["exit"], if i == 2 { 7 } else { 1 });
        assert_eq!(part["run"], m["id"]);
        assert_eq!(report["summary"]["failed"][i - 1]["name"], format!("p{i}"));
        slots.push(fs::read_to_string(w.repo.join(format!("xt-out/part-{i}/artifacts/data/seen-{i}"))).unwrap());
    }
    slots.sort();
    slots.dedup();
    assert_eq!(slots.len(), 3);
    let signed = json(&w, &["record", group]);
    assert_eq!(signed["record"]["results"], *report);
    assert!(signed["record"]["charge"].is_null());
}

#[test]
fn refuses_unpartitioned_commands_and_out_of_range_counts() {
    let w = parallel();
    for (count, cmd) in
        [("3", "touch bad"), ("2", "touch bad; echo {shards}"), ("65", "touch bad; echo {shard}/{shards}")]
    {
        assert!(!w.run(&["run", "-t", "multi", "--shard", count, "--", cmd]).status.success());
    }
    assert!(!w.repo.join("bad").exists());
    assert!(rows(&w).is_empty());
}

#[test]
fn cancelling_one_part_leaves_siblings_alive_and_group_cancel_reaches_everyone() {
    for all in [false, true] {
        let w = parallel();
        let child = w
            .xt(&[
                "run",
                "-t",
                "multi",
                "--timeout",
                "18s",
                "--shard",
                "2",
                "--",
                "touch ready-{shard}; while test ! -f done; do sleep .1; done; echo {shard}/{shards}",
            ])
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        wait_until("both shards", || w.repo.join("ready-1").exists() && w.repo.join("ready-2").exists());
        let r = rows(&w);
        let id = r[usize::from(!all)]["id"].as_str().unwrap();
        let cancel = w.run(&["cancel", id]);
        assert!(cancel.status.success(), "{}", text(&cancel.stderr));
        if !all {
            assert_eq!(rows(&w)[2]["state"], "running");
            fs::write(w.repo.join("done"), "").unwrap();
        }
        let o = child.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(130), "{}", text(&o.stderr));
        let r = rows(&w);
        assert_eq!(r[1]["state"], "cancelled");
        assert_eq!(r[2]["state"], if all { "cancelled" } else { "done" });
        assert_eq!(r[0]["state"], if all { "cancelled" } else { "done" });
    }
}

#[test]
fn remote_parts_share_the_request_snapshot_and_queue_for_one_slot() {
    let w = World::new("");
    fs::write(w.repo.join("a.txt"), "unsaved\n").unwrap();
    let o = w.run(&[
        "run",
        "-t",
        "box",
        "--shard",
        "2",
        "--",
        "bash",
        "-c",
        r#"test "$(cat a.txt)" = unsaved && echo "$1=$XT_SHARD/$XT_SHARDS""#,
        "xt",
        "{shard}/{shards}",
    ]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let out = text(&o.stdout);
    assert!(out.contains("1/2=1/2") && out.contains("2/2=2/2"), "{out}");
    let r = rows(&w);
    let record = |i: usize| json(&w, &["record", r[i]["id"].as_str().unwrap()])["record"]["payload"].clone();
    assert!(record(1).is_string());
    assert_eq!(record(1), record(2));
}
