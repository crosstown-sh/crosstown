mod common;
use common::{World, agent, mcp::Client, wait_until};
use serde_json::json;
use std::fs;

#[test]
fn stdio_rejects_bad_messages_and_never_interprets_tool_output_as_rpc() {
    let w = World::new("");
    let mut c = Client::new(&mut w.xt(&["mcp"]));
    c.raw("bad");
    assert_eq!(c.read()["error"]["code"], -32700);
    c.raw(&"x".repeat(1_048_577));
    assert_eq!(c.read()["error"]["code"], -32700);
    c.send(json!({"jsonrpc":"2.0","id":0,"method":"tools/list"}));
    let list = c.read();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "xt_exec"));
    assert!(tools.iter().any(|t| t["name"] == "xt_rules"));
    assert!(tools.iter().all(|t| t["inputSchema"]["additionalProperties"] == false));
    for (name, args) in [
        ("xt_rules", json!({"agent":"other"})),
        ("xt_approve", json!({"run":"1234"})),
        ("xt_release", json!({"lease":"here"})),
        ("xt_run", json!({"command":"touch bad"})),
        ("xt_run", json!({"command":["touch bad"],"retry_preempted":"true"})),
        ("xt_run", json!({"command":["touch bad"],"retry_preempted":true,"shard":2})),
        ("xt_run", json!({"command":["touch bad"],"secret":["TOKEN=unexpected"]})),
        ("xt_run", json!({"command":["touch bad"],"secret":["XT_KEY"]})),
        ("xt_run", json!({"command":["touch bad"],"secret":vec!["NOTE";33]})),
        ("xt_run", json!({"command":["touch bad"],"config":"x"})),
        ("xt_run", json!({"command":["touch bad"],"need":["ok",false]})),
        ("xt_sessions", json!({"all":true,"target":"box"})),
        ("xt_session", json!({"command":["touch bad"],"share":["bad"]})),
        ("xt_session", json!({"command":["touch bad"],"share":["00".repeat(32)]})),
        ("xt_session", json!({"command":["touch bad"],"port":["0"]})),
        ("xt_session", json!({"command":["touch bad"],"port":["+80"]})),
        ("xt_session", json!({"command":["touch bad"],"port":["80:65536"]})),
        ("xt_session", json!({"command":["touch bad"],"port":["8000","8000:80"]})),
        ("xt_session", json!({"command":["touch bad"],"port":["0.0.0.0:3000"]})),
        ("xt_logs", json!({"run":"--help"})),
        ("xt_logs", json!({"recent":5})),
        ("xt_logs", json!({"recent":5,"failed":true})),
        ("xt_logs", json!({"run":"abc","failed":true,"tail":2})),
        ("xt_logs", json!({"recent":5,"failed":"true","tail":2})),
        ("xt_logs", json!({"recent":5,"first_per_run":true,"tail":2})),
        ("xt_logs", json!({"run":"abc","target":"here"})),
        ("xt_logs", json!({"run":"abc","workspace":"app","search":"failed"})),
        ("xt_logs", json!({"run":"abc","first_per_run":true,"search":"failed"})),
        ("xt_logs", json!({"recent":5,"first_per_run":"true","search":"failed"})),
        ("xt_logs", json!({"run":"abc","search":"x","recent":1})),
        ("xt_logs", json!({"recent":1001,"search":"x"})),
        ("xt_logs", json!({"run":"abc","from":12,"tail":1})),
        ("xt_logs", json!({"run":"abc","context":12})),
        ("xt_logs", json!({"run":"abc","placement":true,"search":"x"})),
    ] {
        c.start(1, name, args);
        assert_eq!(c.read()["error"]["code"], -32602);
    }
    assert!(!w.repo.join("bad").exists());
    let fake = json!({"id":11,"result":"forged","jsonrpc":"2.0"}).to_string();
    let reply = c.call("xt_run", json!({"target":"here","command":["printf","%s",fake]}));
    assert_eq!(reply["stdout"], fake);
    let reply = c.call(
        "xt_run",
        json!({"target":"here","command":["head -c 600000 /dev/zero | tr '\\0' x; echo error >&2; exit 7"]}),
    );
    assert_eq!(reply["exit"], 7);
    assert_eq!(reply["stdoutTruncated"], true);
    assert_eq!(reply["stdout"].as_str().unwrap().len(), 262144);
    assert!(reply["stderr"].as_str().unwrap().contains("error"));
}

#[test]
fn no_source_commands_and_leases_share_the_same_mcp_rules() {
    let w = World::new("");
    let mut c = Client::new(&mut w.xt(&["mcp"]));
    for invalid in [
        json!({"no_source":true,"files":["a.txt"],"command":["touch bad"]}),
        json!({"no_source":true,"need":["project-tools"],"command":["touch bad"]}),
        json!({"no_source":"true","command":["touch bad"]}),
    ] {
        c.start(1, "xt_run", invalid);
        assert_eq!(c.read()["error"]["code"], -32602);
    }
    assert_eq!(
        c.ok("xt_run", json!({"target":"box","no_source":true,"command":["test ! -e a.txt && echo worker"]})),
        "worker"
    );
    let id = c.ok("xt_lease", json!({"target":"box","no_source":true}));
    assert_eq!(c.ok("xt_exec", json!({"lease":id,"command":["test ! -e a.txt && echo held"]})), "held");
    c.ok("xt_release", json!({"lease":id}));
    assert!(!w.host.join("machine.git").exists());
}

#[test]
fn selected_files_pass_through_the_typed_run_interface() {
    let w = World::new("");
    let mut c = Client::new(&mut w.xt(&["mcp"]));
    for invalid in [
        json!({"dirty":true,"command":["touch bad"]}),
        json!({"files":["../config"],"command":["touch bad"]}),
        json!({"files":[],"command":["touch bad"]}),
    ] {
        c.start(1, "xt_run", invalid);
        assert_eq!(c.read()["error"]["code"], -32602);
    }
    assert!(!w.repo.join("bad").exists());
    assert_eq!(
        c.ok("xt_run", json!({"target":"box","files":["sub/*.txt"],"command":["test ! -e a.txt && cat sub/s.txt"]})),
        "s1"
    );
}

#[test]
fn session_ports_round_trip_through_the_worker_lease() {
    // A target label alone cannot enable forwarding on the local machine.
    let w = World::new("tags = [\"ports\"]\n[groups]\nmixed = [\"here\", \"box\"]");
    let mut c = Client::new(&mut w.xt(&["mcp"]));
    let local = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let id = c.ok(
        "xt_session",
        json!({"target":"mixed","command":["sleep","30"],"ttl":"40s","port":[format!("{local}:3000")]}),
    );
    let info = c.json("xt_sessions", json!({}));
    c.ok("xt_release", json!({"lease":id}));
    assert_eq!(info["sessions"][0]["id"], id);
    assert_eq!(info["sessions"][0]["target"], "box");
    assert_eq!(info["sessions"][0]["ports"], json!([{"local":local,"remote":3000}]));
}

#[test]
fn agent_calls_keep_their_identity_through_leases_results_sessions_and_revocation() {
    let w = World::new("");
    assert!(w.run(&["run", "-t", "here", "--", "echo private"]).status.success());
    let key = agent(&w, &["here"], 0);
    let refused = w.xt(&["mcp", "--require-agent"]).env_remove("XT_KEY").output().unwrap();
    assert_eq!(refused.status.code(), Some(125));
    assert!(refused.stdout.is_empty());
    let mut c = Client::new(w.xt(&["mcp", "--require-agent"]).env("XT_KEY", &key));
    let rules = c.json("xt_rules", json!({}));
    assert_eq!(rules["agent"]["name"], "builder");
    assert_eq!(rules["agent"]["usage"]["runs"], 0);
    assert_eq!(rules["agent"]["period"], "lifetime");
    assert!(!rules.to_string().contains(&key));
    let targets = c.json("xt_targets", json!({}));
    assert_eq!(targets["targets"].as_array().unwrap().len(), 1);
    assert_eq!(targets["targets"][0]["name"], "here");
    assert_eq!(c.json("xt_ps", json!({"all":true}))["runs"], json!([]));
    assert_eq!(c.call("xt_run", json!({"target":"box","command":["touch bad"]}))["exit"], 125);
    let id = c.ok("xt_lease", json!({"target":"here","ttl":"1m"}));
    let run = c
        .ok("xt_exec", json!({"lease":id,"command":["test -z \"$XT_KEY\" && echo $XT_RUN"],"artifact":["data=a.txt"]}));
    assert_eq!(c.ok("xt_logs", json!({"run":run})), run);
    assert_eq!(c.ok("xt_logs", json!({"recent":20,"search":"private"})), "");
    assert_eq!(c.ok("xt_logs", json!({"recent":20,"target":"here","search":"private","first_per_run":true})), "");
    assert_eq!(c.ok("xt_logs", json!({"recent":20,"target":"box","search":run})), "");
    let hit = c.json(
        "xt_logs",
        json!({"recent":20,"target":"here","workspace":"app","first_per_run":true,"search":run,"limit":1,"json":true}),
    );
    assert_eq!(hit["run"], run);
    assert_eq!(hit["text"], run);
    assert_eq!(hit["offset"], 0);
    assert_eq!(c.ok("xt_logs", json!({"run":run,"from":hit["next"]})), "");
    assert_eq!(c.ok("xt_logs", json!({"run":run,"tail":1})), run);
    assert_eq!(c.json("xt_results", json!({"run":run}))["report"]["artifacts"][0]["name"], "data");
    assert_eq!(c.json("xt_artifact", json!({"run":run,"name":"data"}))["files"][0]["bytes"], 3);
    let record = c.json("xt_record", json!({"run":run}));
    assert_eq!(record["record"]["principal"]["name"], "builder");
    assert!(!record.to_string().contains(&key));
    c.ok("xt_release", json!({"lease":id}));
    let session = c.ok("xt_session", json!({"target":"here","ttl":"1m","command":["sleep","30"]}));
    assert_eq!(c.json("xt_sessions", json!({}))["sessions"][0]["id"], session);
    c.ok("xt_release", json!({"lease":session}));
    fs::copy(w.root.join("revoke.json"), w.state.join("identity/roster-00000000000000000002.json")).unwrap();
    assert_eq!(c.call("xt_run", json!({"target":"here","command":["touch bad"]}))["exit"], 125);
    assert_eq!(c.call("xt_targets", json!({}))["exit"], 125);
    assert_eq!(c.call("xt_rules", json!({}))["exit"], 125);
    assert!(!w.repo.join("bad").exists());
}

#[test]
fn cancellation_and_disconnect_clean_up_active_jobs() {
    for eof in [false, true] {
        let w = World::new("");
        let mut c = Client::new(&mut w.xt(&["mcp"]));
        c.start(34, "xt_run", json!({"target":"here","timeout":"20s","command":["touch ready; exec sleep 18"]}));
        wait_until("job start", || w.repo.join("ready").exists());
        if !eof {
            c.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":34}}));
            c.send(json!({"jsonrpc":"2.0","id":"p","method":"ping"}));
            assert_eq!(c.read()["id"], "p");
            wait_until("slot release", || c.json("xt_ps", json!({}))["runs"] == json!([]));
            assert_eq!(c.ok("xt_run", json!({"target":"here","command":["echo","available"]})), "available");
        }
        drop(c);
        let ps = w.run(&["ps", "--all", "--json"]);
        let rows: serde_json::Value = serde_json::from_slice(&ps.stdout).unwrap();
        assert!(rows["runs"].as_array().unwrap().iter().any(|r| r["state"] == "cancelled"));
    }
}

#[test]
fn mcp_connections_limit_overflow_details_to_visible_classes() {
    let w = World::new(
        "[targets.secretbox]\nkind='local'\ntags=['private-label']\n[providers.ssh]\ntags=['region=west']\n[intercept]\nmove=true\ntargets=['box']\n",
    );
    let worker_key = agent(&w, &["box"], 0);
    let mut worker = Client::new(w.xt(&["mcp", "--require-agent"]).env("XT_KEY", &worker_key));
    let report = worker.json("xt_connections", json!({}));
    assert_eq!(report["targets"].as_array().unwrap().len(), 1);
    assert_eq!(report["targets"][0]["overflow"], json!({"selected":true,"classes":["check","test"]}));
    assert_eq!(report["targets"][0]["provider_tags"], json!(["region=west"]));
    assert!(!report.to_string().contains("private-label"));
    assert!(!report.to_string().contains("builder@box"));
    assert!(!w.xt(&["overflow", "--off", "--apply"]).env("XT_KEY", &worker_key).output().unwrap().status.success());
}

#[test]
fn mcp_connections_respect_visibility_and_only_propose() {
    let w = World::new("[targets.secretbox]\nkind='local'\n");
    let key = agent(&w, &["here"], 0);
    let config = fs::read(&w.config).unwrap();
    let mut c = Client::new(w.xt(&["mcp", "--require-agent"]).env("XT_KEY", &key));
    let list = c.json("xt_connections", json!({"search":"local"}));
    assert_eq!(list["services"][0]["configured"], json!(["here"]));
    assert_eq!(list["targets"][0]["slots"], 1);
    assert_eq!(list["targets"][0]["auto"], false);
    let fields = list["services"][0]["fields"].as_array().unwrap();
    assert!(fields.iter().any(|f| f["key"] == "placement" && f["member_only"] == true));
    assert_eq!(
        c.json("xt_connect", json!({"service":"local","name":"pool","set":["slots=3"]}))["status"],
        "pending_review"
    );
    for bad in ["placement=automatic", "slots=0", "slots=65537", "hours=09:00-18:00", "power=any", "idle_for=1m"] {
        assert_eq!(c.call("xt_connect", json!({"service":"local","name":"pool","set":[bad]}))["exit"], 125);
    }
    assert!(!list.to_string().contains("secretbox"));
    assert!(
        !w.xt(&["discover", "github", "--auth", "environment"]).env("XT_KEY", &key).output().unwrap().status.success()
    );
    for (service, command) in [
        ("linode", "linode-cli linodes list --json --all-rows"),
        ("vultr", "vultr-cli instance list --per-page 500 --output json"),
    ] {
        let library = c.json("xt_connections", json!({"search":service}));
        assert_eq!(library["services"][0]["fields"][0]["discover"]["provider"]["command"], command);
        assert_eq!(
            c.json("xt_connect", json!({"service":service,"set":["work_dir=/srv/xt"]}))["status"],
            "pending_review"
        );
        assert_eq!(fs::read(&w.config).unwrap(), config);
    }
    let cloud = c.json("xt_connections", json!({"search":"digitalocean"}));
    assert_eq!(
        cloud["services"][0]["fields"][0]["discover"]["provider"]["command"],
        "doctl compute droplet list --output json"
    );
    let proposal = c.json("xt_connect", json!({"service":"digitalocean","set":["work_dir=/srv/xt"]}));
    assert_eq!(proposal["status"], "pending_review");
    assert_eq!(proposal["written"], false);
    assert_eq!(
        c.call("xt_connect", json!({"service":"digitalocean","set":["work_dir=/srv/xt","source=provider"]}))["exit"],
        125
    );
    let ssh = c.json("xt_connections", json!({"search":"tailscale"}));
    let fields = ssh["services"][0]["fields"].as_array().unwrap();
    assert!(fields.iter().any(|f| f["key"] == "platform" && f["detected_by"] == "host"));
    assert!(fields.iter().any(|f| f["key"] == "tags" && f["optional"] == true));
    assert_eq!(
        c.call("xt_connect", json!({"service":"tailscale","set":["work_dir=/srv/xt","tags=cap:ports"]}))["exit"],
        125
    );
    let host = c.json("xt_connect", json!({"service":"tailscale","set":["work_dir=/srv/xt","tags=render,sdk=16"]}));
    assert_eq!(host["status"], "pending_review");
    assert_eq!(host["written"], false);
    let runners = c.json("xt_connections", json!({"search":"tesser"}));
    let profiles = runners["services"][0]["fields"].as_array().unwrap().iter().find(|f| f["key"] == "runs_on").unwrap()
        ["profiles"]
        .as_array()
        .unwrap();
    let label = "tesser-4vcpu-no-snapshot";
    assert!(profiles.iter().any(|p| p["label"] == label && p["arch"] == "x64"));
    let mut app = json!({"service":"tesser","set":["repo=acme/project","auth=github-app",format!("runs_on={label}")]});
    assert_eq!(c.json("xt_connect", app.clone())["status"], "pending_review");
    app["set"].as_array_mut().unwrap().push(json!("client_id=Iv1.other"));
    assert_eq!(c.call("xt_connect", app)["exit"], 125);
    assert_eq!(c.json("xt_connect", json!({"service":"tesser"}))["status"], "pending_review");
    let proposal = c.json(
        "xt_connect",
        json!({"service":"github","name":"worker","set":["repo=acme/runs","provider_tags=region=west"]}),
    );
    assert_eq!(proposal["status"], "pending_review");
    assert_eq!(proposal["written"], false);
    assert_eq!(proposal["target"], "worker");
    let rental = json!({"service":"external","set":["account=team","token_env=TEST_TOKEN","included_minutes=30","max_job_minutes=10","platform=linux-arm64","work_dir=/srv/xt","user=builder"]});
    assert_eq!(c.json("xt_connect", rental.clone())["status"], "pending_review");
    for entry in [
        "minute_rate=0.1",
        "minimum_minutes=0",
        "host_keys=provider",
        "watchdog=off",
        "watchdog_xtd=/xtd",
        "watchdog_socket=/beat",
        "lease_ttl=2m",
        "uptime_max=1h",
        "warm=one-slot",
        "warm_hours=08:00-17:00",
    ] {
        let mut attempt = rental.clone();
        attempt["set"].as_array_mut().unwrap().push(json!(entry));
        assert_eq!(c.call("xt_connect", attempt)["exit"], 125, "{entry}");
    }
    let mut request = json!({"service":"executor","set":["runtime=container","account=team","token_env=TEST_TOKEN","included_minutes=30","max_job_minutes=5","offer=size=first|size=second"]});
    let draft = c.json("xt_connect", request.clone());
    assert_eq!(draft["status"], "pending_review");
    request["set"][5] = json!("offer=size=first|region=second");
    assert_eq!(c.call("xt_connect", request)["exit"], 125);
    assert_eq!(c.call("xt_connect", json!({"service":"github","set":["repo=acme/runs","token=bad"]}))["exit"], 125);
    assert_eq!(c.call("xt_connect",json!({"service":"docker","set":["client=/tmp/bad","socket=/tmp/s","image=sha256:".to_string()+&"0".repeat(64)]}))["exit"],125);
    assert!(!w.xt(&["connect", "local"]).env("XT_KEY", &key).output().unwrap().status.success());
    assert_eq!(fs::read(&w.config).unwrap(), config);
}

#[test]
fn connection_checks_require_a_member_and_only_report_visible_history() {
    let w = World::new("[targets.other]\nkind='local'\n");
    let key = agent(&w, &["here"], 0);
    let mut c = Client::new(w.xt(&["mcp", "--require-agent"]).env("XT_KEY", &key));
    assert_eq!(c.call("xt_check_connection", json!({"target":"other"}))["exit"], 125);
    assert_eq!(c.json("xt_check_connection", json!({"target":"here"}))["status"], "pending_review");
    assert!(!w.xt(&["check-connection", "here"]).env("XT_KEY", &key).output().unwrap().status.success());
    assert!(!w.state.join("checked-here.json").exists());
    let out = w.run(&["check-connection", "here", "--json"]);
    assert!(out.status.success(), "{}", common::text(&out.stderr));
    let receipt: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["passed"], true);
    let list = c.json("xt_connections", json!({}));
    assert_eq!(list["targets"].as_array().unwrap().len(), 1);
    assert_eq!(list["targets"][0]["last_check"], receipt);
}

#[test]
fn management_tools_only_propose_changes_to_visible_targets() {
    let w = World::new("");
    for name in ["build", "hidden"] {
        assert!(
            w.run(&[
                "connect",
                "aws",
                "--name",
                name,
                "--set",
                "host=builder",
                "--set",
                "work_dir=/srv/xt",
                "--set",
                "platform=linux-arm64"
            ])
            .status
            .success()
        );
    }
    let key = agent(&w, &["build"], 0);
    let mut c = Client::new(w.xt(&["mcp", "--require-agent"]).env("XT_KEY", &key));
    let before = fs::read(&w.config).unwrap();
    assert_eq!(
        c.json("xt_edit_connection", json!({"target":"build","set":["host=other"]}))["status"],
        "pending_review"
    );
    assert_eq!(c.json("xt_edit_connection", json!({"target":"build","set":["slots=2"]}))["status"], "pending_review");
    assert_eq!(c.call("xt_edit_connection", json!({"target":"build","set":["placement=automatic"]}))["exit"], 125);
    assert_eq!(c.json("xt_disconnect", json!({"target":"build"}))["written"], false);
    assert_eq!(c.call("xt_disconnect", json!({"target":"hidden"}))["exit"], 125);
    assert_eq!(c.call("xt_edit_connection", json!({"target":"build","set":["auto=true"]}))["exit"], 125);
    assert!(
        !w.xt(&["edit-connection", "build", "--set", "host=other", "--apply"])
            .env("XT_KEY", &key)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!w.run(&["disconnect", "build", "--apply"]).status.success());
    assert_eq!(fs::read(&w.config).unwrap(), before);
}

#[test]
fn provider_reuse_requires_a_member_and_never_exposes_other_targets() {
    let w = World::new("");
    for name in ["build", "hidden"] {
        assert!(
            w.run(&["connect", "tesser", "--name", name, "--set", "repo=team/ci", "--set", "included_minutes=50"])
                .status
                .success()
        );
    }
    let key = agent(&w, &["build"], 0);
    let before = fs::read(&w.config).unwrap();
    let mut c = Client::new(w.xt(&["mcp", "--require-agent"]).env("XT_KEY", &key));
    let report = c.json("xt_connections", json!({}));
    let reuse = &report["targets"][0]["reuse"];
    assert!(reuse["fields"].as_array().unwrap().contains(&json!("repo")));
    assert!(!reuse["fields"].as_array().unwrap().contains(&json!("minute_rate")));
    assert!(reuse.get("provider").is_none() && reuse.get("shared_with").is_none());
    let receipt = c.json("xt_reuse_connection", json!({"target":"build","name":"batch","set":["repo=team/other"]}));
    assert_eq!(receipt["status"], "pending_review");
    assert_eq!(receipt["written"], false);
    assert!(!receipt.to_string().contains("team/ci"));
    for field in
        ["included_minutes=100", "auth=keychain", "placement=automatic", "minute_rate=0.01", "provider_tags=win"]
    {
        assert_eq!(c.call("xt_reuse_connection", json!({"target":"build","name":"batch","set":[field]}))["exit"], 125);
    }
    assert_eq!(c.call("xt_reuse_connection", json!({"target":"hidden","name":"second"}))["exit"], 125);
    assert!(
        !w.xt(&["reuse-connection", "build", "second", "--apply"])
            .env("XT_KEY", &key)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(&w.config).unwrap(), before);
}

#[test]
fn agent_can_tail_only_its_visible_failures() {
    let w = World::new("");
    let key = agent(&w, &["here"], 0);
    let mut c = Client::new(w.xt(&["mcp", "--require-agent"]).env("XT_KEY", &key));
    let failed = c.call("xt_run", json!({"target":"here","command":["echo first; echo failed-here; exit 8"]}));
    assert_eq!(failed["exit"], 8);
    assert_eq!(w.run(&["run", "-t", "here", "--", "echo private; exit 8"]).status.code(), Some(8));
    c.ok("xt_run", json!({"target":"here","command":["echo success"]}));
    let row = c.json("xt_logs", json!({"recent":1,"tail":1,"failed":true,"json":true}));
    assert_eq!(row["text"], "failed-here");
    assert_eq!(row["offset"], 6);
    assert_eq!(c.ok("xt_logs", json!({"recent":10,"tail":2,"failed":true,"search":"private"})), "");
}
