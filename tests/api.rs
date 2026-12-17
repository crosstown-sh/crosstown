mod common;
use common::{World, text, wait_until};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    process::{Child, Stdio},
    time::Duration,
};

struct Console {
    child: Child,
    host: String,
    token: String,
}

impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Console {
    fn open(w: &World, demo: bool) -> Self {
        Self::open_mode(w, demo, false, false)
    }
    fn open_mode(w: &World, demo: bool, approvals: bool, controls: bool) -> Self {
        Self::start(w, demo, approvals, controls, false)
    }
    fn submit(w: &World) -> Self {
        Self::start(w, false, false, false, true)
    }
    fn start(w: &World, demo: bool, approvals: bool, controls: bool, submit: bool) -> Self {
        let mut command = w.xt(&["ui"]);
        command.env("GITHUB_TOKEN", common::fake_github::TOKEN);
        if submit {
            command.arg("--submit");
        }
        if controls {
            command.arg("--controls");
        }
        if approvals {
            command.arg("--approvals");
        }
        if demo {
            command.arg("--demo").env("XT_CONFIG", w.root.join("no-such-file")).env("XT_STATE_DIR", "/dev/null");
        }
        Self::launch(command)
    }
    fn setup(w: &World) -> Self {
        let mut cmd = w.xt(&["ui", "--onboard"]);
        cmd.env("HOME", &w.root);
        Self::launch(cmd)
    }
    fn launch(mut command: std::process::Command) -> Self {
        let mut child = command.env_remove("XT_KEY").stdout(Stdio::piped()).spawn().unwrap();
        let mut link = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut link).unwrap();
        let (host, token) = link.trim().strip_prefix("http://").unwrap().split_once("/#").unwrap();
        assert!(host.starts_with("127.0.0.1:") && token.len() == 64);
        Self { child, host: host.to_string(), token: token.to_string() }
    }
    fn send(&self, path: &str, host: &str, headers: &str) -> TcpStream {
        let mut stream = TcpStream::connect(&self.host).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n").unwrap();
        stream
    }
    fn auth(&self) -> String {
        format!("Authorization: Bearer {}\r\n", self.token)
    }
    fn get(&self, path: &str, headers: &str) -> (u16, String) {
        let mut raw = String::new();
        self.send(path, &self.host, headers).read_to_string(&mut raw).unwrap();
        assert!(!raw.contains(&self.token));
        assert!(raw.contains("Cache-Control: no-store"));
        assert!(!raw.contains("Access-Control-Allow-Origin"));
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), body.to_owned())
    }
    fn json(&self, path: &str) -> Value {
        let (code, body) = self.get(path, &self.auth());
        assert_eq!(code, 200);
        serde_json::from_str(&body).unwrap()
    }
}

#[test]
fn demo_is_isolated_and_rejects_foreign_origins_hosts_and_session_tokens() {
    let w = World::new("");
    let ui = Console::open(&w, true);
    let other = Console::open(&w, true);
    assert_ne!(ui.token, other.token);
    let auth = ui.auth();
    let path = "/v1/snapshot";
    let (code, page) = ui.get("/", "");
    assert_eq!(code, 200);
    assert!(page.contains("/app.js"));
    assert!(page.contains("/crosstown.svg"));
    let (code, mark) = ui.get("/crosstown.svg", "");
    assert_eq!(code, 200);
    assert_eq!(mark, include_str!("../assets/Crosstown.icon/Assets/signal.svg"));
    assert_eq!(ui.get("/crosstown.svg", "Sec-Fetch-Site: cross-site\r\n").0, 403);
    // Fonts load without the session token, so they are public like the page.
    for (path, font) in [
        ("/inter.woff2", &include_bytes!("../src/api/fonts/inter-latin-wght.woff2")[..]),
        ("/plex-400.woff2", include_bytes!("../src/api/fonts/plex-mono-latin-400.woff2")),
        ("/plex-500.woff2", include_bytes!("../src/api/fonts/plex-mono-latin-500.woff2")),
    ] {
        let mut raw = Vec::new();
        ui.send(path, &ui.host, "").read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&raw[..split]);
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert!(head.contains("Content-Type: font/woff2\r\n") && head.contains("font-src 'self'"));
        assert_eq!(&raw[split + 4..], font);
    }
    let (code, credits) = ui.get("/credits.txt", "");
    assert_eq!(code, 200);
    assert!(credits.contains("@fontsource-variable/inter") && credits.contains("SIL OPEN FONT LICENSE Version 1.1"));
    for h in [
        "".into(),
        other.auth(),
        format!("{auth}{auth}"),
        format!("{auth}Host: {}\r\n", ui.host),
        format!("{auth}Origin: https://example.invalid\r\n"),
        format!("{auth}Origin: null\r\n"),
        format!("{auth}Sec-Fetch-Site: cross-site\r\n"),
        format!("{auth}Origin: http://{0}\r\nOrigin: http://{0}\r\n", ui.host),
    ] {
        assert_eq!(ui.get(path, &h).0, 403);
    }
    let mut line = String::new();
    BufReader::new(ui.send(path, "example.invalid", &auth)).read_line(&mut line).unwrap();
    assert!(line.contains("403"));
    assert_eq!(ui.get(path, &format!("{auth}Origin: http://{}\r\n", ui.host)).0, 200);
    assert_eq!(ui.get("/v1/events", "").0, 403);
    assert_eq!(ui.get("/v1/runs/demo-0", "").0, 403);
    assert_eq!(ui.get("/v1/runs/demo-0/log", "").0, 403);
    for invalid in ["../log", "demo-0/log?from=-1", "demo-0/log?from=0&x=1", "bad/log", "demo-0/log/other"] {
        assert_eq!(ui.get(&format!("/v1/runs/{invalid}"), &auth).0, 404);
    }
    assert_eq!(ui.get("/v1/runs/../meta.json", &auth).0, 404);
    assert_eq!(ui.get("/v1/runs/%2E%2E", &auth).0, 404);
    let demo = ui.json(path);
    assert_eq!(demo["version"], 1);
    assert_eq!(demo["demo"], true);
    assert_eq!(demo["runs"][0], ui.json("/v1/runs/demo-0")["run"]);
}

fn snapshot(reader: &mut impl BufRead) -> Value {
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if let Some(body) = line.strip_prefix("data: ") {
            return serde_json::from_str(body).unwrap();
        }
    }
}

#[test]
fn live_events_agree_with_the_cli_and_detail_reads_only_a_bounded_tail() {
    let w = World::new("");
    let gate = w.root.join("gate");
    std::fs::write(&gate, "").unwrap();
    let mut job = w
        .xt(&[
            "run",
            "-t",
            "here",
            "--artifact",
            "source=a.txt",
            "--",
            r#"echo before; while test -e "$GATE"; do sleep .05; done; echo after; exit 21"#,
        ])
        .env("GATE", &gate)
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    w.wait_for_runs("running", 1);
    let ui = Console::open(&w, false);
    let mut reader = BufReader::new(ui.send("/v1/events", &ui.host, &ui.auth()));
    let first = snapshot(&mut reader);
    assert_eq!(first["demo"], false);
    let cli: Value = serde_json::from_slice(&w.run(&["ps", "--json"]).stdout).unwrap();
    assert_eq!(first["runs"], cli["runs"]);
    let id = first["runs"][0]["id"].as_str().unwrap();
    let path = format!("/v1/runs/{id}");
    wait_until("first log line", || ui.json(&path)["log"].as_str().is_some_and(|s| s.contains("before")));
    let mut logs = BufReader::new(ui.send(&format!("{path}/log"), &ui.host, &ui.auth()));
    let start = snapshot(&mut logs);
    assert_eq!(start, json!({"reset":true,"offset":0,"data":"YmVmb3JlCg==","done":false}));
    std::fs::remove_file(gate).unwrap();
    assert_eq!(job.wait().unwrap().code(), Some(21));
    let mut cursor = 7;
    let mut data = String::new();
    loop {
        let frame = snapshot(&mut logs);
        assert_eq!(frame["offset"], cursor);
        assert_eq!(frame["reset"], false);
        if frame["data"] != "" {
            data.push_str(frame["data"].as_str().unwrap());
            cursor = 13;
        }
        if frame["done"] == true {
            break;
        }
    }
    assert_eq!(data, "YWZ0ZXIK");
    let mut resumed = BufReader::new(ui.send(&format!("{path}/log?from=7"), &ui.host, &ui.auth()));
    assert_eq!(snapshot(&mut resumed), json!({"reset":false,"offset":7,"data":"YWZ0ZXIK","done":true}));
    let mut last = snapshot(&mut reader);
    if last["runs"][0]["exit"].is_null() {
        last = snapshot(&mut reader);
    }
    assert_eq!(last["runs"][0]["exit"], 21);
    let detail = ui.json(&path);
    assert!(detail["log"].as_str().unwrap().contains("after"));
    assert_eq!(detail["usage"]["exit"], 21);
    assert_eq!(detail["results"]["artifacts"][0]["name"], "source");
    assert_eq!(detail["signature"]["mode"], "temporary");
    assert!(!detail["results"].to_string().contains(w.repo.to_str().unwrap()));
    assert_eq!(detail["placement"]["decision"]["target"], "here");
    let log = w.state.join("runs").join(id).join("log");
    std::fs::write(&log, "x".repeat(90000)).unwrap();
    let detail = ui.json(&path);
    assert_eq!(detail["truncated"], true);
    assert_eq!(detail["log"].as_str().unwrap().len(), 65536);
    let mut reader = BufReader::new(ui.send(&format!("{path}/log?from=1"), &ui.host, &ui.auth()));
    let tail = snapshot(&mut reader);
    assert_eq!(tail["offset"], 90000 - 65536);
    assert_eq!(tail["reset"], true);
    assert_eq!(tail["data"].as_str().unwrap().len(), 87384);
    std::fs::remove_file(&log).unwrap();
    std::os::unix::fs::symlink(&w.config, &log).unwrap();
    assert!(ui.json(&path)["log"].is_null());
    let mut logs = BufReader::new(ui.send(&format!("{path}/log"), &ui.host, &ui.auth()));
    assert_eq!(snapshot(&mut logs)["data"], "");
    assert!(text(&w.run(&["ps", "--all", "--json"]).stdout).contains(id));
}

#[test]
fn log_follow_keeps_every_byte_of_a_burst_larger_than_the_replay_window() {
    use std::io::Write;
    let w = World::new("");
    let mut job = w
        .xt(&["run", "-t", "here", "--timeout", "18s", "--", "echo ready; sleep 14"])
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    w.wait_for_runs("running", 1);
    let ui = Console::open(&w, false);
    let id = ui.json("/v1/snapshot")["runs"][0]["id"].as_str().unwrap().to_owned();
    let path = format!("/v1/runs/{id}/log");
    let file = w.state.join("runs").join(&id).join("log");
    wait_until("worker output", || std::fs::read(&file).is_ok_and(|s| s == b"ready\n"));
    let mut reader = BufReader::new(ui.send(&path, &ui.host, &ui.auth()));
    let first = snapshot(&mut reader);
    assert_eq!(first["data"], "cmVhZHkK");
    let mut dest = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
    dest.write_all(&vec![b'a'; 160000]).unwrap();
    let mut offset = 6;
    while offset < 160006 {
        let frame = snapshot(&mut reader);
        assert_eq!(frame["offset"], offset);
        assert_eq!(frame["reset"], false);
        let data = frame["data"].as_str().unwrap();
        let n = data.len() * 3 / 4 - data.matches('=').count();
        assert!((1..=65536).contains(&n));
        offset += n;
    }
    assert_eq!(offset, 160006);
    drop(reader);
    assert!(job.try_wait().unwrap().is_none());
    assert!(w.run(&["cancel", &id]).status.success());
    assert_eq!(job.wait().unwrap().code(), Some(130));
}

#[test]
fn an_incomplete_header_does_not_block_other_clients_or_drop_the_first_connection() {
    let w = World::new("");
    let ui = Console::open(&w, true);
    let mut stream = TcpStream::connect(&ui.host).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(stream, "GET /v1/snapshot HTTP/1.1\r\nHost: {}\r\n", ui.host).unwrap();
    assert_eq!(ui.get("/", "").0, 200);
    assert_eq!(ui.get("/v1/snapshot", "").0, 403);
    write!(stream, "{}\r\n", ui.auth()).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    assert!(line.contains("200 OK"), "{line}");
}

#[test]
fn idle_lease_is_visible_without_exposing_the_working_directory() {
    let w = World::new("");
    let out = w.run(&["lease", "-t", "here", "--idle", "30s", "--ttl", "5m"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let id = text(&out.stdout);
    let ui = Console::open(&w, false);
    let snapshot = ui.json("/v1/snapshot");
    let lease = &snapshot["leases"][0];
    assert_eq!(lease["id"], id.trim());
    assert_eq!(lease["state"], "ready");
    assert!(lease["deadline"].as_u64().unwrap() <= snapshot["at"].as_u64().unwrap() + 31);
    assert!(!lease.to_string().contains(w.repo.to_str().unwrap()));
    let out = w.run(&["exec", id.trim(), "--", "echo running"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    wait_until("snapshot refreshed with lease run", || ui.json("/v1/snapshot")["runs"][0]["lease"] == id.trim());
    assert!(w.run(&["release", id.trim()]).status.success());
    wait_until("release appeared in snapshot", || ui.json("/v1/snapshot")["leases"] == serde_json::json!([]));
}

impl Console {
    fn post(&self, path: &str, headers: &str) -> u16 {
        let mut socket = TcpStream::connect(&self.host).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(socket, "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\n{headers}\r\n", self.host).unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        assert!(!reply.contains(&self.token));
        reply.split_whitespace().nth(1).unwrap().parse().unwrap()
    }
}

#[test]
fn spending_decisions_require_an_enabled_session_an_origin_and_the_exact_pending_quote() {
    use common::{
        fake_github::{FakeGithub, TOKEN},
        git,
    };
    use std::fs;
    let w = World::new("");
    let runs = w.root.join("runs.git");
    git(&w.root, &["init", "-q", "--bare", runs.to_str().unwrap()]);
    let fake = FakeGithub::start(&runs, "ids");
    fs::write(
        &w.config,
        format!(
            r#"[targets.gh]
kind="github"
repo="o/r"
runs_on="ubuntu-latest"
api_url="{}"
push_url="{}"
price_per_minute="0.50usd"
[members.operator]
devices=["local"]
budget="1usd"
"#,
            fake.url,
            runs.display()
        ),
    )
    .unwrap();
    let read = Console::open(&w, false);
    let ui = Console::open_mode(&w, false, true, false);
    assert_eq!(read.json("/v1/snapshot")["approvals"], false);
    assert_eq!(ui.json("/v1/snapshot")["approvals"], true);
    for deny in [true, false] {
        let child = w
            .xt(&["run", "-t", "gh", "--timeout", "5m", "--", "echo approved"])
            .env("GITHUB_TOKEN", TOKEN)
            .env("XT_POLL_MS", "100")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pending = None;
        wait_until("waiting for a spending decision", || {
            let snapshot = ui.json("/v1/snapshot");
            pending = snapshot["runs"].as_array().unwrap().iter().find(|r| r["review"].is_object()).cloned();
            pending.is_some()
        });
        let row = pending.unwrap();
        let id = row["id"].as_str().unwrap();
        let path = format!("/v1/runs/{id}/{}", if deny { "deny" } else { "approve" });
        let review = &row["review"];
        let tag = format!("If-Match: \"{}\"\r\n", review["revision"].as_str().unwrap());
        assert_eq!(review["request"]["maximum_usd_micros"], 7_500_000);
        assert_eq!(review["request"]["limits"][0]["name"], "operator");
        let detail_path = format!("/v1/runs/{id}");
        let proposal = &read.json(&detail_path)["placement"];
        assert_eq!(proposal["approval_revision"], review["revision"]);
        assert_eq!(proposal["approval"], review["request"]);
        assert_eq!(proposal["proposal"]["target"], "gh");
        assert!(proposal["decision"].is_null() && proposal["slot"].is_null());
        let auth = ui.auth();
        let origin = format!("Origin: http://{}\r\n", ui.host);
        let headers = format!("{auth}{origin}{tag}");
        assert_eq!(read.post(&path, &format!("{}Origin: http://{}\r\n{tag}", read.auth(), read.host)), 403);
        for h in [
            format!("{auth}{tag}"),
            format!("{origin}{tag}"),
            format!("{auth}Origin: https://example.invalid\r\n{tag}"),
            format!("{headers}Content-Length: 0\r\n"),
            format!("{headers}Sec-Fetch-Site: cross-site\r\n"),
        ] {
            assert_eq!(ui.post(&path, &h), 403);
        }
        assert_eq!(ui.get(&path, &auth).0, 404);
        assert_eq!(ui.post(&path, &format!("{auth}{origin}")), 428);
        assert_eq!(ui.post(&path, &format!("{headers}{tag}")), 428);
        assert_eq!(ui.post(&path, &format!("{auth}{origin}If-Match: \"{}\"\r\n", "0".repeat(64))), 409);
        assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
        assert_eq!(ui.post(&path, &headers), 200);
        assert_eq!(ui.post(&path, &headers), 409);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(if deny { 125 } else { 0 }), "{}", text(&out.stderr));
        assert_eq!(fake.seen(|s| s.dispatches.len()), usize::from(!deny));
        let placement = &ui.json(&detail_path)["placement"];
        if deny {
            assert_eq!(placement["approval_state"], "denied");
            assert!(placement["decision"].is_null());
        } else {
            assert_eq!(placement["decision"]["target"], "gh");
            assert_eq!(placement["slot"], 1);
            assert!(placement["proposal"].is_null());
        }
    }
    let data: Value = serde_json::from_slice(&w.run(&["usage", "--json"]).stdout).unwrap();
    let path = format!("/v1/usage/{}", data["month"].as_str().unwrap());
    assert_eq!(ui.json(&path), data);
    assert_eq!(ui.get(&path, "").0, 403);
    assert_eq!(ui.get("/v1/usage/2026-13", &ui.auth()).0, 400);
    assert_eq!(ui.get("/v1/usage/../../meta", &ui.auth()).0, 400);
}

#[test]
fn console_controls_check_the_current_hold_and_cancel_only_exact_live_owners() {
    let w = World::new("");
    let mut job = w
        .xt(&["run", "-t", "here", "--timeout", "30s", "--", "sleep 25"])
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    w.wait_for_runs("running", 1);
    let ui = Console::open_mode(&w, false, false, true);
    let approvals = Console::open_mode(&w, false, true, false);
    let read = Console::open(&w, false);
    let headers = |c: &Console| format!("{}Origin: http://{}\r\n", c.auth(), c.host);
    let auth = headers(&ui);
    let snapshot = ui.json("/v1/snapshot");
    let id = snapshot["runs"][0]["id"].as_str().unwrap();
    let cancel = format!("/v1/runs/{id}/cancel");
    let hold = "/v1/targets/here/hold";
    let unhold = "/v1/targets/here/unhold";
    let tag = |s: &Value| {
        let row = s["targets"].as_array().unwrap().iter().find(|v| v["name"] == "here").unwrap();
        format!("{auth}If-Match: \"{}\"\r\n", row["hold_revision"].as_str().unwrap())
    };
    assert_eq!(snapshot["controls"], true);
    assert_eq!(snapshot["approvals"], false);
    assert_eq!(ui.post(&format!("/v1/runs/{id}/approve"), &auth), 403);
    for c in [&read, &approvals] {
        assert_eq!(c.post(&cancel, &headers(c)), 403);
        assert_eq!(c.post(hold, &headers(c)), 403);
    }
    assert_eq!(ui.post(hold, &ui.auth()), 403);
    assert_eq!(ui.post(hold, &auth), 428);
    assert_eq!(ui.post("/v1/targets/../hold", &tag(&snapshot)), 404);
    assert_eq!(ui.post("/v1/targets/missing/hold", &tag(&snapshot)), 404);
    assert_eq!(ui.post(hold, &tag(&snapshot)), 200);
    assert_eq!(ui.post(hold, &tag(&snapshot)), 409);
    let held = ui.json("/v1/snapshot");
    assert_eq!(held["runs"][0]["state"], "running");
    assert!(job.try_wait().unwrap().is_none());
    let result = w.run(&["hold", "here", "--reason", "other member"]);
    assert!(result.status.success(), "{}", text(&result.stderr));
    assert_eq!(ui.post(unhold, &tag(&held)), 409);
    let fresh = Console::open_mode(&w, false, false, true);
    assert_eq!(ui.post(unhold, &tag(&fresh.json("/v1/snapshot"))), 200);
    assert_eq!(ui.post(&format!("/v1/runs/{}/cancel", &id[..8]), &auth), 404);
    assert_eq!(ui.post(&cancel, &auth), 202);
    assert!(!job.wait().unwrap().success());
    assert_eq!(ui.json(&format!("/v1/runs/{id}"))["run"]["state"], "cancelled");
    assert_eq!(ui.post(&cancel, &auth), 409);
}

fn path(n: u32) -> String {
    format!("/v1/requests/{n:032x}")
}

impl Console {
    fn headers(&self) -> String {
        format!("{}Origin: http://{}\r\nContent-Type: application/json\r\n", self.auth(), self.host)
    }
    fn payload(&self, n: u32, body: &str, headers: &str, split: bool) -> (u16, String) {
        self.post_body(&path(n), body, headers, split)
    }
    fn post_body(&self, route: &str, body: &str, headers: &str, split: bool) -> (u16, String) {
        let mut stream = TcpStream::connect(&self.host).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        let command = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\n{headers}\r\n",
            route,
            self.host,
            body.len()
        );
        if split {
            stream.write_all(command.as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(30));
            stream.write_all(body.as_bytes()).unwrap();
        } else {
            write!(stream, "{command}{body}").unwrap();
        }
        // A rejected POST can get its complete response before the client
        // finishes sending. Frame by Content-Length instead of waiting for
        // EOF, which can be a reset when the server leaves input unread.
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut head).unwrap(), 0, "incomplete reply to {route}");
        }
        let length = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        let response = String::from_utf8(bytes).unwrap();
        assert!(!head.contains(&self.token) && !response.contains(&self.token));
        (head.split_whitespace().nth(1).unwrap().parse().unwrap(), response)
    }
    fn send_request(&self, n: u32, operation: &str, args: Value) -> Value {
        let data = serde_json::json!({"operation":operation,"arguments":args}).to_string();
        let (code, s) = self.payload(n, &data, &self.headers(), true);
        assert!(matches!(code, 200 | 202), "{code} {s}");
        let r: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(r["operation"], operation);
        assert_eq!(r["id"], format!("{n:032x}"));
        r
    }
    fn finished(&self, n: u32, exit: u32) -> Value {
        let mut last = Value::Null;
        wait_until("request completion", || {
            last = self.json(&path(n));
            last["state"] != "running"
        });
        assert_eq!(last["state"], "finished", "{last}");
        assert_eq!(last["exit"], exit, "{last}");
        last
    }
}

#[test]
fn provider_secret_selection_survives_submission_and_is_bound_to_the_request() {
    use serde_json::json;
    let w = World::new("");
    let adapter = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-executor.py");
    let cfg = format!(
        r#"
[providers.demo.executor]
account="demo"
protocol=["/usr/bin/python3","{}","{}"]
runtime="vm"
env=["STUDIO_AUTH"]
[targets.builder]
kind="executor"
provider="demo"
auto=false
slots=1
offer.size="small"
included_minutes=40
max_job_minutes=5
provider_secrets=["PACKAGE_KEY","NOTE"]
secrets=["NOTE"]
"#,
        adapter.display(),
        w.root.display()
    );
    std::fs::write(&w.config, cfg).unwrap();
    let mut command = w.xt(&["ui", "--submit"]);
    command.env("STUDIO_AUTH", "fixture-credential");
    let ui = Console::launch(command);
    let args = json!({"target":"builder","need":["cap:provider_secrets"],"secret":["PACKAGE_KEY"],
        "command":["test \"${#NOTE}\" = 12 && test \"${#PACKAGE_KEY}\" = 13 && echo ready"]});
    ui.send_request(1, "run", args.clone());
    let done = ui.finished(1, 0);
    assert_eq!(ui.send_request(1, "run", args.clone()), done);
    let mut other = json!({"operation":"run","arguments":args});
    other["arguments"]["secret"] = json!(["NOTE"]);
    assert_eq!(ui.payload(1, &other.to_string(), &ui.headers(), false).0, 409);
    let detail = ui.json(&format!("/v1/runs/{}", done["run"].as_str().unwrap()));
    assert!(detail["log"].as_str().unwrap().contains("ready"));
    for value in ["private-memo", "synthetic-key", "fixture-credential"] {
        assert!(!detail.to_string().contains(value));
        assert!(!done.to_string().contains(value));
    }
    assert_eq!(std::fs::read_to_string(w.root.join("calls")).unwrap().lines().filter(|s| *s == "submit").count(), 1);
}

#[test]
fn no_source_uses_existing_files_and_a_retry_cannot_add_a_checkout() {
    use serde_json::json;
    let w = World::new("");
    let ui = Console::submit(&w);
    let args = json!({"target":"box","no_source":true,"command":["test ! -e a.txt && echo worker"]});
    ui.send_request(1, "run", args.clone());
    let done = ui.finished(1, 0);
    let detail = ui.json(&format!("/v1/runs/{}", done["run"].as_str().unwrap()));
    assert_eq!(detail["run"]["no_source"], true);
    assert_eq!(detail["usage"]["no_source"], true);
    assert_eq!(ui.send_request(1, "run", args.clone()), done);
    let mut other = json!({"operation":"run","arguments":args});
    other["arguments"]["no_source"] = false.into();
    assert_eq!(ui.payload(1, &other.to_string(), &ui.headers(), false).0, 409);
    assert!(!w.host.join("machine.git").exists());
}

#[test]
fn selected_files_show_up_in_the_receipt_and_a_repost_cannot_change_the_input() {
    use serde_json::json;
    let w = World::new("");
    let ui = Console::submit(&w);
    let args = json!({"target":"box","files":["a.txt"],"dirty":true,"command":["test ! -e c.txt && cat a.txt"]});
    ui.send_request(1, "run", args.clone());
    let done = ui.finished(1, 0);
    let detail = ui.json(&format!("/v1/runs/{}", done["run"].as_str().unwrap()));
    assert_eq!(detail["run"]["files"], json!({"count":1,"bytes":3}));
    assert!(detail["log"].as_str().unwrap().contains("a1"));
    std::fs::write(w.repo.join("a.txt"), "next").unwrap();
    assert_eq!(ui.send_request(1, "run", args), done);
    let other = json!({"operation":"run","arguments":{"target":"box","files":["c.txt"],"command":["cat c.txt"]}});
    assert_eq!(ui.payload(1, &other.to_string(), &ui.headers(), false).0, 409);
}

#[test]
fn submission_survives_console_restart_and_duplicate_posts() {
    use serde_json::json;
    let w = World::new("");
    let ui = Console::submit(&w);
    assert_eq!(ui.json("/v1/snapshot")["submit"], true);
    let args = json!({"target":"here","timeout":"12s","command":["echo started >>count; while ! test -f ready; do sleep .05; done; echo response; exit 27"]});
    let first = ui.send_request(1, "run", args.clone());
    assert_eq!(first["state"], "running");
    wait_until("first invocation", || w.repo.join("count").is_file());
    let before = ui.json(&path(1));
    let id = before["run"].as_str().unwrap();
    assert_eq!(ui.json(&format!("/v1/runs/{id}"))["run"]["state"], "running");
    drop(ui);
    let next = Console::submit(&w);
    assert_eq!(next.send_request(1, "run", args.clone()), before);
    let other = json!({"operation":"run","arguments":{"target":"here","command":["echo duplicate >>count"]}});
    assert_eq!(next.payload(1, &other.to_string(), &next.headers(), false).0, 409);
    std::fs::write(w.repo.join("ready"), "").unwrap();
    let done = next.finished(1, 27);
    assert_eq!(done["run"], id);
    assert_eq!(next.send_request(1, "run", args), done);
    assert_eq!(std::fs::read_to_string(w.repo.join("count")).unwrap(), "started\n");
    assert!(next.json(&format!("/v1/runs/{id}"))["log"].as_str().unwrap().contains("response"));
}

#[test]
fn vm_retry_keeps_the_original_request_key_and_cannot_run_a_third_time() {
    let w = common::lending::lending_lab("once");
    let ui = Console::submit(&w);
    let args = serde_json::json!({"target":"lab","timeout":"20s","command":["true"],"retry_preempted":true});
    ui.send_request(82, "run", args.clone());
    let finished = ui.finished(82, 17);
    let parent = finished["retry_of"].as_str().unwrap();
    let child = finished["run"].as_str().unwrap();
    assert_ne!(parent, child);
    assert_eq!(ui.json(&format!("/v1/runs/{parent}"))["run"]["state"], "preempted");
    assert_eq!(ui.json(&format!("/v1/runs/{child}"))["run"]["retry_of"], parent);
    assert_eq!(ui.send_request(82, "run", args.clone()), finished);
    let mut changed = args;
    changed["retry_preempted"] = false.into();
    let body = serde_json::json!({"operation":"run","arguments":changed});
    assert_eq!(ui.payload(82, &body.to_string(), &ui.headers(), false).0, 409);
    assert_eq!(std::fs::read_to_string(w.root.join("ran")).unwrap().lines().count(), 2);
}

#[test]
fn submission_has_an_independent_permission_and_strict_request_framing() {
    let w = World::new("");
    let body = r#"{"operation":"run","arguments":{"target":"here","command":["touch nope"]}}"#;
    for ui in [Console::open(&w, false), Console::open_mode(&w, false, true, true), Console::open(&w, true)] {
        assert_eq!(ui.json("/v1/snapshot")["submit"], false);
        assert_eq!(ui.payload(2, body, &ui.headers(), false).0, 403);
        assert_eq!(ui.get(&path(2), &ui.auth()).0, 403);
    }
    let ui = Console::submit(&w);
    let headers = ui.headers();
    for h in [
        ui.auth(),
        headers.replace("application/json", "text/plain"),
        headers.replace(&ui.host, "evil.test"),
        headers.replace(&ui.token, "absent"),
        format!("{headers}Transfer-Encoding: chunked\r\n"),
        format!("{headers}Content-Length: {}\r\n", body.len()),
        format!("{headers}Content-Type: application/json\r\n"),
    ] {
        assert_eq!(ui.payload(2, body, &h, false).0, 403);
    }
    for data in [
        r#"{"operation":"approve","arguments":{}}"#,
        r#"{"operation":"run","arguments":{"command":["true"],"secret":["TOKEN=unexpected"]}}"#,
        r#"{"operation":"run","arguments":{"command":["true"],"secret":["XT_KEY"]}}"#,
        r#"{"operation":"run","arguments":{"command":[]}}"#,
        r#"{"operation":"run","arguments":{"command":["touch nope"],"files":[]}}"#,
        r#"{"operation":"run","arguments":{"command":["touch nope"],"files":["../secret"]}}"#,
        r#"{"operation":"run","arguments":{"command":["touch nope"],"dirty":true}}"#,
        r#"{"operation":"run","arguments":{"command":["touch nope"],"port":["8080"]}}"#,
        r#"{"operation":"session","arguments":{"command":["touch nope"],"port":["8080:80","08080"]}}"#,
        r#"{"operation":"session","arguments":{"command":["touch nope"],"port":["0.0.0.0:80"]}}"#,
        r#"{"operation":"session","arguments":{"command":["touch nope"],"port":["1:65536"]}}"#,
        r#"{"operation":"run","arguments":{"command":["true"],"paid":"always"}}"#,
        r#"{"operation":"run","arguments":{"command":["true"],"cwd":"/"}}"#,
        r#"{"operation":"release","arguments":{"lease":"here"}}"#,
        r#"{"operation":"run","arguments":{},"argv":[]}"#,
        "{}",
        "{",
    ] {
        assert_eq!(ui.payload(2, data, &headers, false).0, 400, "{data}");
    }
    assert_eq!(ui.get(&path(2), &ui.auth()).0, 404);
    assert_eq!(ui.get("/v1/requests/../../config", &ui.auth()).0, 404);
    assert_eq!(ui.post("/v1/targets/here/hold", &headers), 403);
    assert!(!w.repo.join("nope").exists());
    assert!(!w.run(&["ui", "--demo", "--submit"]).status.success());
}

#[test]
fn lease_exec_release_and_queued_cancellation_share_cli_state() {
    use serde_json::json;
    let w = World::new("");
    let ui = Console::submit(&w);
    let headers = ui.headers();
    ui.send_request(3, "lease", json!({"target":"here","idle":"30s","ttl":"2m"}));
    let acquired = ui.finished(3, 0);
    let lease = acquired["lease"].as_str().unwrap();
    assert!(lease.starts_with("l-"));
    let cli: Value = serde_json::from_slice(&w.run(&["leases", "--json"]).stdout).unwrap();
    assert_eq!(cli["leases"][0]["id"], lease);
    ui.send_request(4, "run", json!({"target":"here","timeout":"10s","command":["touch unwanted"]}));
    wait_until("queued API request", || ui.json(&path(4))["run"].is_string());
    let cancel = format!("{}/cancel", path(4));
    assert_eq!(ui.post(&cancel, &headers), 202);
    let cancelled = ui.finished(4, 130);
    assert_eq!(cancelled["cancellation_requested"], true);
    assert_eq!(ui.post(&cancel, &headers), 409);
    assert!(!w.repo.join("unwanted").exists());
    ui.send_request(
        5,
        "exec",
        json!({"lease":lease,"command":["sh","-c","echo hello >out; exit 11"],"artifact":["copy=out"]}),
    );
    let run = ui.finished(5, 11);
    assert_eq!(run["lease"], lease);
    let detail = ui.json(&format!("/v1/runs/{}", run["run"].as_str().unwrap()));
    assert_eq!(detail["run"]["lease"], lease);
    assert_eq!(detail["results"]["artifacts"][0]["name"], "copy");
    ui.send_request(6, "release", json!({"lease":lease}));
    assert_eq!(ui.finished(6, 0)["lease"], lease);
    let cli: Value = serde_json::from_slice(&w.run(&["leases", "--json"]).stdout).unwrap();
    assert_eq!(cli["leases"], json!([]));
}

#[test]
fn concurrent_submitters_and_lost_owners_never_dispatch_twice() {
    use serde_json::json;
    let w = World::new("");
    let a = Console::submit(&w);
    let b = Console::submit(&w);
    let args = json!({"target":"here","command":["echo once >>counter; sleep 8"],"timeout":"12s"});
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for ui in [&a, &b, &a, &b, &a, &b, &a, &b] {
            let args = args.clone();
            let gate = &start;
            scope.spawn(move || {
                gate.wait();
                ui.send_request(7, "run", args);
            });
        }
    });
    wait_until("counter", || w.repo.join("counter").is_file());
    let receipt = a.json(&path(7));
    let id = receipt["run"].as_str().unwrap();
    let meta: Value =
        serde_json::from_slice(&std::fs::read(w.state.join("runs").join(id).join("meta.json")).unwrap()).unwrap();
    let pid = meta["pid"].as_i64().unwrap();
    assert!(pid > 1);
    assert!(std::process::Command::new("kill").args(["-KILL", &pid.to_string()]).status().unwrap().success());
    wait_until("unknown request", || b.json(&path(7))["state"] == "unknown");
    assert_eq!(b.send_request(7, "run", args)["state"], "unknown");
    let cleanup = w.run(&["cancel", id]);
    assert!(cleanup.status.success(), "{}", text(&cleanup.stderr));
    assert_eq!(std::fs::read_to_string(w.repo.join("counter")).unwrap(), "once\n");
    assert_eq!(std::fs::read_dir(w.state.join("runs")).unwrap().count(), 1);
}

#[test]
fn shard_group_and_detached_session_get_stable_links() {
    use serde_json::json;
    let w = World::new("");
    let ui = Console::submit(&w);
    ui.send_request(8, "run", json!({"target":"here","command":["echo {shard} of {shards}"],"shard":2}));
    let done = ui.finished(8, 0);
    let group = done["run"].as_str().unwrap();
    let detail = ui.json(&format!("/v1/runs/{group}"));
    assert_eq!(detail["run"]["shard"]["index"], 0);
    assert_eq!(detail["run"]["shard"]["total"], 2);
    ui.send_request(9, "session", json!({"target":"here","name":"console","ttl":"45s","command":["sleep 30"]}));
    let done = ui.finished(9, 0);
    let id = done["lease"].as_str().unwrap();
    let list: Value = serde_json::from_slice(&w.run(&["sessions", "--json"]).stdout).unwrap();
    assert_eq!(list["sessions"][0]["id"], id);
    ui.send_request(10, "release", json!({"lease":id}));
    ui.finished(10, 0);
    let list: Value = serde_json::from_slice(&w.run(&["sessions", "--json"]).stdout).unwrap();
    assert_eq!(list["sessions"], json!([]));
}

#[test]
fn submission_requires_a_complete_bounded_body_and_a_valid_key() {
    let w = World::new("");
    let ui = Console::submit(&w);
    for (id, len, body, want) in [
        (path(11), "65537", "", 413),
        (path(12), "3", "{}", 400),
        (path(13), "+2", "{}", 400),
        (path(14), "02", "{}", 400),
    ] {
        let mut socket = TcpStream::connect(&ui.host).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        write!(
            socket,
            "POST {id} HTTP/1.1\r\nHost: {}\r\nContent-Length: {len}\r\n{}\r\n{body}",
            ui.host,
            ui.headers()
        )
        .unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with(&format!("HTTP/1.1 {want}")), "{reply}");
    }
    assert!(!w.state.join("requests").exists());
    assert!(std::fs::read_dir(w.state.join("runs")).unwrap().next().is_none());
}

#[test]
fn submit_cannot_implicitly_pay_or_answer_its_own_quote() {
    use common::{fake_github::FakeGithub, git};
    use serde_json::json;
    let w = World::new("");
    let repo = w.root.join("test.git");
    git(&w.root, &["init", "-q", "--bare", repo.to_str().unwrap()]);
    let fake = FakeGithub::start(&repo, "ids");
    std::fs::write(
        &w.config,
        format!(
            r#"[targets.ci]
kind="github"
repo="org/app"
runs_on="ubuntu-latest"
api_url="{}"
push_url="{}"
price_per_minute="0.50usd"
[defaults]
paid="always"
"#,
            fake.url,
            repo.display()
        ),
    )
    .unwrap();
    let ui = Console::submit(&w);
    let mut args = json!({"target":"ci","command":["echo build"],"timeout":"5m"});
    ui.send_request(15, "run", args.clone());
    let first = ui.finished(15, 125);
    assert!(first["run"].is_null(), "{first}");
    assert!(first["error"].as_str().unwrap().contains("may not pay"), "{first}");
    assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
    args["paid"] = json!("ask");
    ui.send_request(16, "run", args.clone());
    let mut review = None;
    wait_until("review quote", || {
        review = ui.json("/v1/snapshot")["runs"].as_array().unwrap().iter().find(|r| r["review"].is_object()).cloned();
        review.is_some()
    });
    let row = review.unwrap();
    let id = row["id"].as_str().unwrap();
    assert_eq!(ui.json(&path(16))["run"], id);
    let revision = row["review"]["revision"].as_str().unwrap();
    assert_eq!(
        ui.post(&format!("/v1/runs/{id}/approve"), &format!("{}If-Match: \"{revision}\"\r\n", ui.headers())),
        403
    );
    assert!(w.run(&["approve", id, "--deny"]).status.success());
    let denied = ui.finished(16, 125);
    assert_eq!(ui.send_request(16, "run", args), denied);
    assert_eq!(fake.seen(|s| s.dispatches.len()), 0);
}

impl Console {
    fn terminal(&self, id: &str) -> (BufReader<TcpStream>, String, String) {
        let mut reader = self.terminal_stream(id, "attach");
        let data = event(&mut reader, "attached");
        (reader, data["attachment"].as_str().unwrap().into(), data["run"].as_str().unwrap().into())
    }
    fn terminal_stream(&self, id: &str, mode: &str) -> BufReader<TcpStream> {
        let mut stream = TcpStream::connect(&self.host).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(9))).unwrap();
        write!(
            stream,
            "POST /v1/sessions/{id}/{mode} HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\n{}\r\n",
            self.host,
            self.headers()
        )
        .unwrap();
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).unwrap();
        assert!(status.contains("200 OK"), "{status}");
        reader
    }
    fn input(&self, key: &str, n: u32, action: Value) -> u16 {
        let data = serde_json::json!({"sequence":n,"action":action});
        self.post_body(&format!("/v1/terminals/{key}"), &data.to_string(), &self.headers(), false).0
    }
}

fn event(reader: &mut impl BufRead, name: &str) -> Value {
    let end = std::time::Instant::now() + Duration::from_secs(12);
    let mut kind = String::new();
    while std::time::Instant::now() < end {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0, "stream ended while waiting for {name}");
        if let Some(s) = line.strip_prefix("event: ") {
            kind = s.trim().to_owned();
        }
        if let Some(s) = line.strip_prefix("data: ")
            && kind == name
        {
            return serde_json::from_str(s).unwrap();
        }
    }
    panic!("timeout waiting for {name}")
}

#[test]
fn terminal_input_is_exclusive_sequenced_and_never_replayed_on_local_and_ssh() {
    use serde_json::json;
    for target in ["here", "box"] {
        let w = World::new("");
        let ui = Console::submit(&w);
        let out = w.run(&[
            "session",
            "--detach",
            "-t",
            target,
            "--ttl",
            "60s",
            "--",
            r#"echo ready; read a; echo "$a"; stty size; read b; echo "$a and $b"; exit 19"#,
        ]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let id = text(&out.stdout).trim().to_owned();
        let endpoint = format!("/v1/sessions/{id}/attach");
        let deny = Console::open_mode(&w, false, true, true);
        assert_eq!(deny.post(&endpoint, &deny.headers()), 403);
        let (mut stream, key, run) = ui.terminal(&id);
        let initial = event(&mut stream, "output");
        assert_eq!(initial["offset"], 0);
        assert_eq!(ui.post(&endpoint, &ui.headers()), 409);
        assert_eq!(w.run(&["attach", &id]).status.code(), Some(125));
        let data = json!({"data":"Zmlyc3QK"});
        assert_eq!(deny.input(&key, 1, data.clone()), 403);
        assert_eq!(ui.input(&key, 1, json!({"data":"//=="})), 400);
        assert_eq!(ui.input(&key, 1, json!({"rows":0,"columns":44})), 400);
        assert_eq!(ui.input(&key, 2, data.clone()), 409);
        assert_eq!(ui.input(&key, 1, json!({"rows":42,"columns":101})), 200);
        assert_eq!(ui.input(&key, 2, data.clone()), 200);
        assert_eq!(ui.input(&key, 2, data.clone()), 409);
        let logs = || std::fs::read_to_string(w.state.join("runs").join(&run).join("log")).unwrap();
        wait_until("tty size", || logs().contains("42 101") && logs().ends_with('\n'));
        assert_eq!(ui.input(&key, 3, json!({"detach":true})), 200);
        event(&mut stream, "detached");
        let restore = format!("/v1/sessions/{id}/restore");
        assert_eq!(deny.post(&restore, &deny.headers()), 403);
        for invalid in ["-1", "01", "1&from=1", "18446744073709551616"] {
            assert_eq!(ui.post(&format!("{restore}?from={invalid}"), &ui.headers()), 404);
        }
        let start = logs().len() - 1;
        let mut resume = ui.terminal_stream(&id, &format!("restore?from={start}"));
        assert_eq!(event(&mut resume, "restoring")["offset"], start);
        let tail = event(&mut resume, "output");
        assert_eq!(tail["offset"], start);
        assert_eq!(tail["data"], "Cg==");
        let token = event(&mut resume, "attached");
        assert_eq!(token["offset"], start + 1);
        assert_eq!(ui.input(token["attachment"].as_str().unwrap(), 1, json!({"detach":true})), 200);
        event(&mut resume, "detached");
        let mut second = ui.terminal_stream(&id, "restore");
        let replay = event(&mut second, "restoring");
        assert_eq!(replay["run"], run);
        assert_eq!(replay["length"], logs().len());
        assert!(replay.get("attachment").is_none());
        assert_eq!(event(&mut second, "output")["offset"], 0);
        let size = event(&mut second, "geometry");
        assert_eq!(size["rows"], 42);
        assert_eq!(size["columns"], 101);
        assert!(size["offset"].as_u64().unwrap() > 0);
        assert_eq!(event(&mut second, "output")["offset"], size["offset"]);
        let attached = event(&mut second, "attached");
        assert_eq!(attached["run"], run);
        assert_eq!(attached["offset"], replay["length"]);
        let key2 = attached["attachment"].as_str().unwrap().to_owned();
        assert_ne!(key, key2);
        assert_eq!(ui.input(&key, 4, data), 409);
        assert_eq!(ui.input(&key2, 1, json!({"data":"c2Vjb25kCg=="})), 200);
        let ended = event(&mut second, "ended");
        assert_eq!(ended["exit"], 19, "{ended} {}", logs());
        assert!(logs().contains("first and second"));
    }
}

#[test]
fn a_closed_terminal_stream_relinquishes_input_without_ending_the_command() {
    let w = World::new("");
    let ui = Console::submit(&w);
    let session = w.run(&[
        "session",
        "--detach",
        "-t",
        "here",
        "--ttl",
        "30s",
        "--",
        "echo ready; read x; echo received; exit 4",
    ]);
    assert!(session.status.success());
    let id = text(&session.stdout).trim().to_owned();
    let (mut stream, key, run) = ui.terminal(&id);
    event(&mut stream, "output");
    stream.get_ref().shutdown(std::net::Shutdown::Both).unwrap();
    drop(stream);
    let invalid = serde_json::json!({"data":"eAo="});
    let log = w.state.join("runs").join(run).join("log");
    // A stale input generation cannot be used once the stream is gone.
    wait_until("keyboard lock released", || {
        let child =
            w.xt(&["attach", &id]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let mut child = child;
        let _ = child.stdin.take().unwrap().write_all(&[0x1d]);
        child.wait().unwrap().success()
    });
    assert_eq!(ui.input(&key, 1, invalid.clone()), 409);
    let (mut stream, new_key, _) = ui.terminal(&id);
    assert_ne!(key, new_key);
    assert_eq!(ui.input(&new_key, 1, invalid), 200);
    assert_eq!(event(&mut stream, "ended")["exit"], 4);
    assert!(std::fs::read_to_string(log).unwrap().contains("received"));
}

#[test]
fn device_status_verifies_the_latest_roster_without_exposing_grants_or_falling_back() {
    let w = World::new("");
    let status = || w.run(&["device", "status", "--json"]);
    let initial: Value = serde_json::from_slice(&status().stdout).unwrap();
    assert_eq!(initial, serde_json::json!({"status":"local"}));
    assert!(!w.state.join("identity").exists());
    let key = common::agent(&w, &["here"], 5);
    let cli: Value = serde_json::from_slice(&status().stdout).unwrap();
    assert_eq!(cli["status"], "trusted");
    assert_eq!(cli["devices"][0], cli["device"]);
    assert_eq!(cli["revision"], "1");
    assert!(cli.get("agents").is_none());
    assert!(!cli.to_string().contains("ALLOWED_TOKEN"));
    assert!(!w.xt(&["device", "status", "--json"]).env("XT_KEY", key).output().unwrap().status.success());
    let config = std::fs::read_to_string(&w.config)
        .unwrap()
        .replace("[targets.box]", &format!("[targets.box]\nworker_queue=true\nworker_device={}", cli["device"]));
    std::fs::write(&w.config, config).unwrap();
    let ui = Console::open(&w, false);
    let initial = ui.json("/v1/snapshot");
    assert_eq!(initial["roster"], cli);
    assert_eq!(initial["targets"][0]["worker_device"], cli["device"]);
    let file = w.state.join("identity/roster-00000000000000000002.json");
    std::fs::write(&file, r#"{"revision":2,"devices":[],"signature":"bad"}"#).unwrap();
    let bad = status();
    assert!(!bad.status.success() && bad.stdout.is_empty());
    wait_until("bad roster cleared", || ui.json("/v1/snapshot")["roster"] == serde_json::json!({"status":"invalid"}));
    let invalid = ui.json("/v1/snapshot");
    assert!(invalid.get("spending").is_none());
    assert!(invalid["targets"][0].get("worker_device").is_none());
    std::fs::copy(w.root.join("revoke.json"), file).unwrap();
    wait_until("verified revision", || ui.json("/v1/snapshot")["roster"]["revision"] == "2");
}

const PREVIEW: &str = "/v1/onboarding/preview";
const APPLY: &str = "/v1/onboarding/apply";
const LOCAL: &str = r#"{"target":{"source":"local","name":"desk"},"tags":["tools=17.2"],"slots":3}"#;

impl Console {
    fn plan(&self, body: &str) -> Value {
        let (code, preview) = self.post_body(PREVIEW, body, &self.headers(), true);
        assert_eq!(code, 200, "{preview}");
        let data: Value = serde_json::from_str(&preview).unwrap();
        assert_eq!(data["written"], false);
        assert_eq!(data["revision"].as_str().unwrap().len(), 64);
        data
    }
    fn apply(&self, body: &str, plan: &Value) -> u16 {
        let headers = format!("{}If-Match: {}\r\n", self.headers(), plan["revision"]);
        self.post_body(APPLY, body, &headers, false).0
    }
}

#[test]
fn onboarding_permission_is_independent_and_requires_same_origin_and_a_review() {
    let w = World::new("");
    let original = std::fs::read(&w.config).unwrap();
    assert!(!w.xt(&["ui", "--onboard"]).env("XT_KEY", "fake").output().unwrap().status.success());
    assert!(!w.run(&["ui", "--onboard", "--demo"]).status.success());
    for view in [Console::open(&w, true), Console::open_mode(&w, false, true, true), Console::submit(&w)] {
        assert_eq!(view.json("/v1/snapshot")["onboard"], false);
        assert_eq!(view.get("/v1/onboarding/ssh", &view.auth()).0, 403);
        assert_eq!(view.post_body(PREVIEW, LOCAL, &view.headers(), false).0, 403);
    }
    let ui = Console::setup(&w);
    assert_eq!(ui.get("/v1/onboarding/ssh", "").0, 403);
    assert_eq!(ui.payload(2, LOCAL, &ui.headers(), false).0, 403);
    let headers = ui.headers();
    for other in [
        headers.replace(&ui.host, "foreign.invalid"),
        headers.replace("application/json", "text/plain"),
        format!("{headers}Sec-Fetch-Site: cross-site\r\n"),
        format!("{headers}Content-Length: 0\r\n"),
    ] {
        assert_eq!(ui.post_body(PREVIEW, LOCAL, &other, false).0, 403);
    }
    assert_eq!(ui.post_body(APPLY, LOCAL, &headers, false).0, 428);
    for bad in [
        r#"{"target":{"source":"local","name":"x","env":{}}}"#,
        r#"{"target":{"source":"local","name":"x","hours":"09:00-09:00"}}"#,
        r#"{"target":{"source":"local","name":"x","idle_for":"secret-value"}}"#,
        r#"{"target":{"source":"ssh","name":"x","host":"box","work_dir":"/srv/x","hours":"19:00-08:00"}}"#,
        r#"{"target":{"source":"template","name":"x","target":"password='secret-value'"}}"#,
        r#"{"target":{"source":"aliases","names":["here"],"work_dir":"/tmp/host","file":"secret-value"}}"#,
        r#"{"target":{"source":"local","name":"x"},"slots":0}"#,
    ] {
        let (code, reply) = ui.post_body(PREVIEW, bad, &headers, false);
        assert_eq!(code, 400);
        assert!(!reply.contains("secret-value"));
    }
    assert_eq!(std::fs::read(&w.config).unwrap(), original);
}

#[test]
fn first_run_review_binds_the_content_and_session_and_can_only_be_applied_once() {
    let mut w = World::new("");
    w.config = w.root.join("fresh/targets.toml");
    let ui = Console::setup(&w);
    let other = Console::setup(&w);
    let snap = ui.json("/v1/snapshot");
    assert_eq!(snap["onboard"], true);
    assert_eq!(snap["targets"], serde_json::json!([]));
    assert_eq!(snap["submit"], false);
    let plan = ui.plan(LOCAL);
    assert_eq!(plan["targets"][0]["auto"], true);
    assert!(!w.config.parent().unwrap().exists());
    assert_eq!(other.apply(LOCAL, &plan), 409);
    assert_eq!(ui.apply(&LOCAL.replace("desk", "other"), &plan), 409);
    assert_eq!(ui.apply(&LOCAL.replace("17.2", "16.1"), &plan), 409);
    assert!(!w.config.parent().unwrap().exists());
    assert_eq!(ui.apply(LOCAL, &plan), 200);
    let written = std::fs::read_to_string(&w.config).unwrap();
    assert_eq!(ui.apply(LOCAL, &plan), 409);
    assert_eq!(std::fs::read_to_string(&w.config).unwrap(), written);
    let snap = ui.json("/v1/snapshot");
    assert_eq!(snap["targets"][0]["name"], "desk");
    assert_eq!(snap["targets"][0]["slots"], 3);
    let out = w.run(&["run", "-t", "desk", "--need", "tools=17.2", "--", "echo started"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), "started");
}

#[test]
fn tailnet_machines_are_counted_listed_and_added_in_one_reviewed_change() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let w = World::new("");
    let bin = w.root.join("fake-bin");
    fs::create_dir(&bin).unwrap();
    for (name, body) in [
        ("tailscale", "#!/bin/sh\necho x >> \"$HOME/tailscale-calls\"\nexec /bin/cat \"$HOME/status.json\"\n"),
        (
            "ssh",
            "#!/bin/sh\necho \"$@\" >> \"$HOME/ssh-calls\"\nprintf 'Linux aarch64\\n8\\n17179869184\\n/home/ci\\n'\n",
        ),
    ] {
        fs::write(bin.join(name), body).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let peer = |name: &str, tags: Value| json!({"HostName":name,"DNSName":format!("{name}.tail.example."),"OS":"linux","Online":true,"Tags":tags});
    fs::write(
        w.root.join("status.json"),
        json!({"BackendState":"Running","Peer":{"a":peer("alpha",json!(["tag:crosstown"])),"b":peer("beta",json!([])),
            "c":{"HostName":"phone","DNSName":"phone.tail.example.","OS":"iOS","Online":true}}})
        .to_string(),
    )
    .unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let launch = |onboard: bool| {
        let mut cmd = w.xt(if onboard { &["ui", "--onboard"][..] } else { &["ui"] });
        cmd.env("HOME", &w.root).env("PATH", &path);
        Console::launch(cmd)
    };
    let body = r#"{"source":"tailnet","check":true}"#;
    let view = launch(false);
    assert_eq!(view.post_body("/v1/onboarding/machines", body, &view.headers(), false).0, 403);
    drop(view);
    let reads = || fs::read_to_string(w.root.join("tailscale-calls")).map_or(0, |t| t.lines().count());
    let ui = launch(true);
    // The snapshot counts machines without connecting to them.
    let snap = ui.json("/v1/snapshot");
    assert_eq!(snap["tailnet"], json!({"found":2,"new":2}));
    assert!(fs::read_to_string(w.root.join("ssh-calls")).is_err());
    let before = reads();
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(ui.json("/v1/snapshot")["tailnet"]["found"], 2);
    assert_eq!(reads(), before, "the tailnet read is cached");
    for bad in [r#"{"source":"tailnet","names":["x"]}"#, r#"{"source":"cloud"}"#, "{"] {
        assert_eq!(ui.post_body("/v1/onboarding/machines", bad, &ui.headers(), false).0, 400, "{bad}");
    }
    let (code, reply) =
        ui.post_body("/v1/onboarding/machines", r#"{"source":"tailnet","check":false}"#, &ui.headers(), false);
    assert_eq!(code, 200, "{reply}");
    let list: Value = serde_json::from_str(&reply).unwrap();
    assert!(list["machines"][0]["check"].is_null(), "a plain list never connects");
    assert!(fs::read_to_string(w.root.join("ssh-calls")).is_err());
    let (code, reply) = ui.post_body("/v1/onboarding/machines", body, &ui.headers(), false);
    assert_eq!(code, 200, "{reply}");
    let list: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!((list["found"].as_u64(), list["new"].as_u64()), (Some(2), Some(2)));
    let alpha = &list["machines"][0];
    assert_eq!(alpha["device"], "alpha");
    assert_eq!(alpha["check"]["platform"], "linux-arm64");
    assert_eq!(
        alpha["suggested"],
        json!({"name":"alpha","slots":2,"tags":["crosstown"],"selected":true,
        "work_dir":"/home/ci/.local/share/crosstown/work"})
    );
    assert_eq!(list["machines"][1]["suggested"]["selected"], false);
    assert_eq!(list["machines"][2]["skip"], "unsupported_os");
    // One review shows both targets; one confirmation saves both.
    let good = json!({"target":{"source":"machines","from":"tailnet","machines":[
        {"host":"alpha.tail.example","name":"alpha","platform":"linux-arm64","work_dir":"/home/ci/x","slots":2,"tags":["crosstown"]},
        {"host":"beta.tail.example","name":"b2","platform":"linux-arm64","work_dir":"/home/ci/x","slots":1,"tags":[]}]}});
    let change = good.to_string();
    let broken: [fn(&mut Value); 7] = [
        |v| v["target"]["machines"][1]["host"] = json!("phone.tail.example"),
        |v| v["target"]["machines"][1]["host"] = json!("nobody.tail.example"),
        |v| v["target"]["machines"][1]["platform"] = json!("macos-arm64"),
        |v| v["target"]["machines"][1]["name"] = json!("alpha"),
        |v| v["target"]["machines"][1]["tags"] = json!(["os"]),
        |v| v["target"]["host_keys"] = json!([]),
        |v| v["slots"] = json!(3),
    ];
    for edit in broken {
        let mut bad = good.clone();
        edit(&mut bad);
        let (code, reply) = ui.post_body(PREVIEW, &bad.to_string(), &ui.headers(), false);
        assert_eq!(code, 400, "{bad} {reply}");
    }
    let plan = ui.plan(&change);
    let names: Vec<_> = plan["targets"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["alpha", "b2"]);
    assert_eq!(plan["targets"][0]["auto"], false);
    assert_eq!(ui.apply(&change, &plan), 200);
    let cfg: toml::Table = toml::from_str(&fs::read_to_string(&w.config).unwrap()).unwrap();
    assert_eq!(cfg["targets"]["alpha"]["host"].as_str(), Some("alpha.tail.example"));
    assert_eq!(cfg["targets"]["b2"]["catalog"].as_str(), Some("tailscale"));
    let (_, reply) = ui.post_body("/v1/onboarding/machines", r#"{"source":"tailnet"}"#, &ui.headers(), false);
    let list: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(list["new"], 0);
    assert_eq!(list["machines"][1]["configured"], "b2");
}

#[test]
fn changed_aliases_or_config_require_a_fresh_review_of_the_whole_batch() {
    use std::fs;
    let w = World::new("");
    let ui = Console::setup(&w);
    let file = w.root.join(".ssh/config");
    fs::create_dir(file.parent().unwrap()).unwrap();
    fs::write(&file, "Host north south\n HostName old.example\n").unwrap();
    assert_eq!(ui.json("/v1/onboarding/ssh")["candidates"]["north"], "north");
    let body = r#"{"target":{"source":"aliases","names":["north","south"],"work_dir":"/srv/xt"}}"#;
    let plan = ui.plan(body);
    assert_eq!(plan["targets"][0]["auto"], false);
    fs::write(&file, "Host north south\n HostName new.example\n").unwrap();
    assert_eq!(ui.apply(body, &plan), 409);
    let plan = ui.plan(body);
    let changed = format!("{}# keep manual edits", fs::read_to_string(&w.config).unwrap());
    fs::write(&w.config, &changed).unwrap();
    assert_eq!(ui.apply(body, &plan), 409);
    assert_eq!(fs::read_to_string(&w.config).unwrap(), changed);
    let other = Console::setup(&w);
    let a = ui.plan(body);
    let b = other.plan(body);
    let mut codes = std::thread::scope(|scope| {
        let one = scope.spawn(|| ui.apply(body, &a));
        let two = scope.spawn(|| other.apply(body, &b));
        [one.join().unwrap(), two.join().unwrap()]
    });
    codes.sort();
    assert_eq!(codes, [200, 409]);
    let written = fs::read_to_string(&w.config).unwrap();
    assert!(written.starts_with(&changed));
    for name in ["north", "south"] {
        assert_eq!(written.matches(&format!("[targets.{name}]")).count(), 1);
    }
}

#[test]
fn provider_and_first_offer_are_reviewed_together_and_do_not_mutate_existing_routes() {
    let w = World::new("");
    let ui = Console::setup(&w);
    let body=serde_json::json!({"target":{"source":"template","name":"batch","target":
        "kind='executor'\nprovider='studio'\nslots=2\noffer={size='large'}\nincluded_minutes=100\nmax_job_minutes=5\n[env]\nPRIVATE='sensitive-text'",
        "provider":"tags=['pool=west']\n[executor]\naccount='demo'\nprotocol=['/no-adapter']\nruntime='container'"}}).to_string();
    let original = std::fs::read_to_string(&w.config).unwrap();
    // A credential-like variable is forbidden on this connector.
    let (code, message) = ui.post_body(PREVIEW, &body, &ui.headers(), false);
    assert_eq!(code, 400);
    assert!(!message.contains("sensitive-text"));
    let body = body.replace("PRIVATE=", "EXAMPLE=");
    let plan = ui.plan(&body);
    assert!(!plan.to_string().contains("sensitive-text"));
    assert_eq!(plan["new_provider"], "studio");
    assert_eq!(plan["targets"][0]["tags"][0], "pool=west");
    let conflict = body.replace("studio", "ssh");
    assert_eq!(ui.post_body(PREVIEW, &conflict, &ui.headers(), false).0, 400);
    assert_eq!(std::fs::read_to_string(&w.config).unwrap(), original);
    assert_eq!(ui.apply(&body, &plan), 200);
    let written = std::fs::read_to_string(&w.config).unwrap();
    assert!(written.starts_with(&original));
    assert!(written.contains("[providers.studio.executor]"));
    assert!(written.contains("[targets.batch]"));
    let another = body.replace("batch", "more");
    assert_eq!(ui.post_body(PREVIEW, &another, &ui.headers(), false).0, 400);
}

#[test]
fn pairing_is_a_separate_member_permission_and_never_uses_an_untrusted_origin() {
    let w = World::new("");
    assert!(!w.xt(&["ui", "--pairing"]).env("XT_KEY", "bad").output().unwrap().status.success());
    assert!(!w.run(&["ui", "--pairing", "--demo"]).status.success());
    let path = "/v1/pairing";
    // Even if authorization regresses this invalid request cannot use the keychain.
    let body = r#"{"action":"init","confirm":false}"#;
    for ui in
        [Console::open(&w, true), Console::open_mode(&w, false, true, true), Console::submit(&w), Console::setup(&w)]
    {
        assert_eq!(ui.json("/v1/snapshot")["pairing"], false);
        assert_eq!(ui.post_body(path, body, &ui.headers(), false).0, 403);
    }
    let mut cmd = w.xt(&["ui", "--pairing"]);
    cmd.env("XT_CONFIG", w.root.join("new/targets.toml"));
    let ui = Console::launch(cmd);
    let view = ui.json("/v1/snapshot");
    assert_eq!(view["pairing"], true);
    assert_eq!(ui.json("/v1/usage/2000-12")["month"], "2000-12");
    assert_eq!(view["onboard"], false);
    assert_eq!(view["targets"], serde_json::json!([]));
    assert_eq!(ui.get(path, &ui.auth()).0, 404);
    for bad in [
        ui.headers().replace(&ui.host, "foreign.invalid"),
        ui.headers().replace("application/json", "text/plain"),
        format!("{}Sec-Fetch-Site: cross-site\r\n", ui.headers()),
        ui.headers().replace(&ui.token, "wrong"),
    ] {
        assert_eq!(ui.post_body(path, body, &bad, false).0, 403);
    }
    assert_eq!(ui.post_body(path, body, &ui.headers(), true).0, 400);
    assert_eq!(ui.post_body(PREVIEW, LOCAL, &ui.headers(), false).0, 403);
    assert_eq!(ui.payload(2, LOCAL, &ui.headers(), false).0, 403);
    assert!(!w.state.join("identity").exists());
    assert!(!w.root.join("new").exists());
}

const SHIMS: &str = "/v1/onboarding/shims";

impl Console {
    fn shim_change(&self, plan: &Value, action: &str) -> (u16, String) {
        let headers = format!("{}If-Match: {}\r\n", self.headers(), plan["revision"]);
        self.post_body(SHIMS, &serde_json::json!({"action":action}).to_string(), &headers, false)
    }
}

#[test]
fn shim_setup_requires_a_current_session_review_and_shares_the_cli_switch() {
    use std::fs;
    let w = World::new("[intercept]\ntools=['just','just','npm']\nmove=true\ntargets=['box']");
    let dir = w.state.join("shims");
    let ui = Console::setup(&w);
    let body = r#"{"action":"install"}"#;
    for view in [
        Console::open(&w, false),
        Console::open(&w, true),
        Console::submit(&w),
        Console::open_mode(&w, false, true, true),
    ] {
        assert_eq!(view.get(SHIMS, &view.auth()).0, 403);
        assert_eq!(view.post_body(SHIMS, body, &view.headers(), false).0, 403);
    }
    assert_eq!(ui.get(SHIMS, "").0, 403);
    let preview = ui.json(SHIMS);
    assert_eq!(preview["target"], "here");
    assert_eq!(preview["movement"], serde_json::json!(["box"]));
    let routes = preview["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 4);
    let route = |name: &str| routes.iter().find(|r| r["class"] == name).unwrap();
    assert_eq!(route("test")["targets"], serde_json::json!(["box"]));
    assert_eq!(route("browser")["refused"][0], "box lacks browser");
    assert_eq!(route("build")["refused"][0], "box needs declared build outputs");
    assert!(preview["enabled"].is_null());
    assert!(preview["shell"].is_null());
    assert_eq!(preview["actions"], serde_json::json!(["install", "capture_on"]));
    assert_eq!(preview["tools"].as_array().unwrap().iter().filter(|v| *v == "just").count(), 1);
    assert_eq!(ui.post_body(SHIMS, body, &ui.headers(), false).0, 428);
    assert_eq!(ui.shim_change(&preview, "enable").0, 409);
    assert_eq!(ui.shim_change(&preview, "invalid").0, 400);
    let headers = format!("{}If-Match: {}\r\n", ui.headers(), preview["revision"]);
    assert_eq!(ui.post_body(SHIMS, body, &headers.replace(&ui.host, "foreign.invalid"), false).0, 403);
    assert_eq!(ui.post_body(SHIMS, r#"{"action":"install","path":"/elsewhere"}"#, &headers, false).0, 400);
    assert_eq!(Console::setup(&w).shim_change(&preview, "install").0, 409);
    let raw = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, format!("{raw}\n# manually edited")).unwrap();
    assert_eq!(ui.shim_change(&preview, "install").0, 409);
    assert!(!dir.exists());
    let fresh = ui.json(SHIMS);
    let (code, reply) = ui.shim_change(&fresh, "install");
    assert_eq!(code, 200, "{reply}");
    let installed: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(installed["enabled"], true);
    assert_eq!(installed["tools"], installed["links"]);
    assert_eq!(installed["path"]["on_path"], false);
    assert!(installed["shell"].as_str().unwrap().contains("export PATH="));
    assert_eq!(
        dir.join("just").canonicalize().unwrap(),
        std::path::Path::new(env!("CARGO_BIN_EXE_xt")).canonicalize().unwrap()
    );
    assert_eq!(ui.shim_change(&fresh, "install").0, 409);
    assert!(text(&w.run(&["shims", "status"]).stdout).contains("shims on"));
    assert!(w.run(&["shims", "off"]).status.success());
    let off = ui.json(SHIMS);
    assert_eq!(off["enabled"], false);
    assert!(off["shell"].is_null());
    assert_eq!(ui.shim_change(&off, "enable").0, 200);
    // Same state, different switch generation.
    assert_eq!(ui.shim_change(&installed, "disable").0, 409);
    assert_eq!(ui.shim_change(&ui.json(SHIMS), "disable").0, 200);
    assert!(text(&w.run(&["shims", "status"]).stdout).contains("shims off"));
    fs::write(&w.config, raw.replace("'just','just'", "'newtool'")).unwrap();
    let update = ui.json(SHIMS);
    assert_eq!(update["actions"], serde_json::json!(["install", "capture_on"]));
    assert_eq!(ui.shim_change(&update, "install").0, 200);
    assert!(dir.join("newtool").is_symlink());
    assert!(dir.join("just").is_symlink());
    fs::write(&w.config, "").unwrap();
    let no_local = ui.json(SHIMS);
    assert!(no_local["target"].is_null());
    assert!(no_local["shell"].is_null());
    assert_eq!(ui.shim_change(&no_local, "disable").0, 200);
    assert_eq!(ui.json(SHIMS)["actions"], serde_json::json!([]));
}

#[test]
fn shim_review_never_adopts_a_foreign_executable_directory_or_switch() {
    use std::{fs, os::unix::fs::symlink};
    let w = World::new("");
    let ui = Console::setup(&w);
    let dir = w.state.join("shims");
    let plan = ui.json(SHIMS);
    let outside = w.root.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &dir).unwrap();
    assert_eq!(ui.shim_change(&plan, "install").0, 409);
    assert!(!w.run(&["setup", "shims"]).status.success());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    fs::remove_file(&dir).unwrap();
    fs::create_dir(&dir).unwrap();
    let owner = dir.join(".xt-exec");
    symlink("/a/different/xt", &owner).unwrap();
    assert_eq!(ui.get(SHIMS, &ui.auth()).0, 503);
    assert_eq!(ui.shim_change(&plan, "install").0, 409);
    assert_eq!(owner.read_link().unwrap().to_str().unwrap(), "/a/different/xt");
    fs::remove_file(&owner).unwrap();
    fs::write(dir.join("cargo"), "untouched").unwrap();
    assert_eq!(ui.shim_change(&plan, "install").0, 409);
    assert_eq!(fs::read_to_string(dir.join("cargo")).unwrap(), "untouched");
    assert!(!owner.is_symlink());
    fs::remove_file(dir.join("cargo")).unwrap();
    assert!(w.run(&["setup", "shims"]).status.success());
    let ready = ui.json(SHIMS);
    let switch = dir.join(".xt-enabled");
    fs::remove_file(&switch).unwrap();
    symlink(&w.config, &switch).unwrap();
    let original = fs::read(&w.config).unwrap();
    assert_eq!(ui.shim_change(&ready, "disable").0, 409);
    assert!(switch.is_symlink());
    assert_eq!(fs::read(&w.config).unwrap(), original);
}

#[test]
fn target_checks_need_an_explicit_session_and_review_and_exclude_executors() {
    let w = World::new("[targets.ci]\nkind='github'\nrepo='o/r'\nruns_on='ubuntu-latest'\ntags=['software']");
    let path = "/v1/targets/box/probe";
    let open = || {
        let mut cmd = w.xt(&["ui", "--probes"]);
        cmd.env("PATH", "/usr/bin:/bin");
        Console::launch(cmd)
    };
    let ui = open();
    let state = ui.json("/v1/snapshot");
    assert_eq!(state["probes"], true);
    let tag = |name: &str| {
        let row = state["targets"].as_array().unwrap().iter().find(|v| v["name"] == name).unwrap();
        format!("If-Match: \"{}\"\r\n", row["probe"]["revision"].as_str().unwrap())
    };
    let box_tag = tag("box");
    let approved = format!("{}{box_tag}", ui.headers());
    for other in
        [Console::open(&w, false), Console::open_mode(&w, false, false, true), Console::submit(&w), Console::setup(&w)]
    {
        let snap = other.json("/v1/snapshot");
        assert_eq!(snap["probes"], false);
        assert!(snap["targets"][0].get("probe").is_none());
        assert_eq!(other.post(path, &format!("{}{box_tag}", other.headers())), 403);
    }
    assert!(state["targets"][1].get("probe").is_none());
    assert_eq!(ui.post("/v1/targets/ci/probe", &approved), 403);
    assert_eq!(ui.post("/v1/targets/../probe", &approved), 404);
    assert_eq!(ui.post("/v1/targets/box/hold", &approved), 403);
    assert_eq!(ui.post(path, &ui.auth()), 403);
    assert_eq!(ui.post(path, &ui.headers()), 428);
    assert_eq!(ui.post(path, &format!("{approved}{box_tag}")), 428);
    assert_eq!(ui.post(path, &format!("{}{}", ui.headers(), tag("here"))), 409);
    let other = open();
    assert_eq!(other.post(path, &format!("{}{box_tag}", other.headers())), 409);
    let cfg = std::fs::read_to_string(&w.config).unwrap();
    std::fs::write(&w.config, format!("{cfg}\n# settings changed\n")).unwrap();
    assert_eq!(ui.post(path, &approved), 409);
    assert!(!w.host.join("helpers").exists());
    std::fs::write(&w.config, cfg).unwrap();
    assert_eq!(ui.post(path, &approved), 200);
    let refreshed = ui.json("/v1/snapshot");
    assert!(refreshed["targets"][0]["software"]["inventory"].is_object());
    assert!(refreshed["runs"].as_array().unwrap().is_empty());
    assert!(!w.host.join("app.git").exists());
}

#[test]
fn signed_checks_bind_the_member_revision_and_hide_broken_rosters() {
    use std::fs;
    let w = World::new("");
    common::agent(&w, &["box"], 0);
    let pin: Value = serde_json::from_slice(&fs::read(w.state.join("identity/pin.json")).unwrap()).unwrap();
    let cfg = fs::read_to_string(&w.config)
        .unwrap()
        .replace("[targets.box]", &format!("[targets.box]\nworker_queue=true\nworker_device={}", pin["device"]));
    fs::write(&w.config, cfg).unwrap();
    fs::write(
        w.host.join("queue.toml"),
        format!("slots=1\n[trust]\nstate_dir='{}'\ntarget='box'\n", w.state.display()),
    )
    .unwrap();
    let mut cmd = w.xt(&["ui", "--probes"]);
    cmd.env("PATH", "/usr/bin:/bin");
    let ui = Console::launch(cmd);
    let path = "/v1/targets/box/probe";
    let tag = |s: &Value| {
        format!("{}If-Match: \"{}\"\r\n", ui.headers(), s["targets"][0]["probe"]["revision"].as_str().unwrap())
    };
    let first = tag(&ui.json("/v1/snapshot"));
    let next = w.state.join("identity/roster-00000000000000000002.json");
    fs::copy(w.root.join("revoke.json"), &next).unwrap();
    assert_eq!(ui.post(path, &first), 409);
    assert!(!w.host.join("helpers").exists());
    wait_until("new review", || ui.json("/v1/snapshot")["roster"]["revision"] == "2");
    let current = tag(&ui.json("/v1/snapshot"));
    assert_eq!(ui.post(path, &current), 200);
    assert_eq!(ui.json("/v1/snapshot")["targets"][0]["reading"]["worker_queue"]["roster_revision"], "2");
    fs::write(w.host.join("queue.toml"), "slots=1").unwrap();
    assert_eq!(ui.post(path, &current), 502);
    let failed = ui.json("/v1/snapshot");
    let worker = &failed["targets"][0];
    assert!(worker["reading"].is_null());
    assert_eq!(worker["free_slots"], serde_json::json!([]));
    assert!(worker["software"]["inventory"].is_object());
    fs::write(next, "damaged").unwrap();
    assert_eq!(ui.post(path, &current), 503);
    wait_until("check hidden", || ui.json("/v1/snapshot")["targets"][0].get("probe").is_none());
    assert!(!w.host.join("app.git").exists());
}

#[test]
fn login_queue_uses_its_own_scope_and_a_session_bound_definition() {
    use std::fs;
    let w = World::new("");
    let route = "/v1/login-queue";
    for ui in [Console::open(&w, false), Console::open(&w, true), Console::setup(&w), Console::submit(&w)] {
        assert_eq!(ui.json("/v1/snapshot")["login_queue"], false);
        assert_eq!(ui.get(route, &ui.auth()).0, 403);
        assert_eq!(ui.post("/v1/login-queue/remove", &ui.headers()), 403);
    }
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let launch = || {
        let mut cmd = w.xt(&["ui", "--login-queue"]);
        cmd.env("HOME", &w.root).env("XDG_CONFIG_HOME", w.root.join("config"));
        Console::launch(cmd)
    };
    let ui = launch();
    assert_eq!(ui.get(route, "").0, 403);
    assert_eq!(ui.get(SHIMS, &ui.auth()).0, 403);
    let snapshot = ui.json("/v1/snapshot");
    assert_eq!(snapshot["login_queue"], true);
    for key in ["submit", "probes", "pairing", "onboard", "approvals", "controls"] {
        assert_eq!(snapshot[key], false);
    }
    let review = ui.json(route);
    assert_eq!(review["actions"], json!(["install"]));
    assert_eq!(review["target"], "here");
    assert_eq!(review["installed"], false);
    assert_eq!(review["config"], json!(w.config));
    let file = std::path::Path::new(review["file"].as_str().unwrap());
    assert!(file.starts_with(&w.root) && !file.exists());
    let printed = w
        .xt(&["setup", "xtd", "--print"])
        .env("HOME", &w.root)
        .env("XDG_CONFIG_HOME", w.root.join("config"))
        .output()
        .unwrap();
    assert!(printed.status.success());
    assert_eq!(review["definition"], String::from_utf8(printed.stdout).unwrap());
    assert_ne!(launch().json(route)["revision"], review["revision"]);
    let tag = format!("{}If-Match: {}\r\n", ui.headers(), review["revision"]);
    assert_eq!(ui.post("/v1/login-queue/remove", &ui.auth()), 403);
    assert_eq!(ui.post("/v1/login-queue/remove", &ui.headers()), 428);
    assert_eq!(ui.post("/v1/login-queue/remove", &tag), 409);
    fs::write(&w.config, "").unwrap();
    let next = ui.json(route);
    assert_eq!(next["reason"], "local_target");
    assert_eq!(next["actions"], json!([]));
    assert_ne!(next["revision"], review["revision"]);
    assert_eq!(ui.post("/v1/login-queue/install", &tag), 409);
    assert!(!file.exists());
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, review["definition"].as_str().unwrap()).unwrap();
    assert_eq!(ui.json(route)["actions"], json!(["remove"]));
    fs::write(file, "unrelated definition").unwrap();
    assert_eq!(ui.get(route, &ui.auth()).0, 503);
    assert_eq!(fs::read_to_string(file).unwrap(), "unrelated definition");
}

#[test]
fn saved_log_search_is_scoped_bounded_and_stable_while_output_grows() {
    let w = World::new("");
    assert!(w.run(&["run", "-t", "here", "--", "echo sample"]).status.success());
    let ui = Console::open(&w, false);
    let snapshot = ui.json("/v1/snapshot");
    let id = snapshot["runs"][0]["id"].as_str().unwrap();
    let path = format!("/v1/runs/{id}/log/search");
    let file = w.state.join("runs").join(id).join("log");
    let post = |body: Value| ui.post_body(&path, &body.to_string(), &ui.headers(), false);
    let search = |body: Value| {
        let (code, data) = post(body);
        assert_eq!(code, 200, "{data}");
        serde_json::from_str::<Value>(&data).unwrap()
    };
    let body = r#"{"search":"sample"}"#;
    assert_eq!(ui.post_body(&path, body, &ui.auth(), true).0, 403);
    assert_eq!(ui.post_body(&path, body, &ui.headers().replace(&ui.token, "wrong"), false).0, 403);
    assert_eq!(ui.post_body(&path, body, &ui.headers().replace("http://", "https://"), false).0, 403);
    assert_eq!(ui.post_body(&path, body, &ui.headers().replace("application/json", "text/plain"), false).0, 403);
    assert_eq!(ui.post_body(&format!("/v1/runs/{id}/cancel"), body, &ui.headers(), false).0, 403);
    for invalid in [
        json!({"search":""}),
        json!({"search":"a\nb"}),
        json!({"search":"x".repeat(4097)}),
        json!({"search":"sample","path":"targets.toml"}),
        json!({"search":"a","from":-1}),
        json!({"search":"a","limit":0}),
        json!({"search":"a","limit":25}),
        json!({"search":"a","limit":null}),
    ] {
        assert_eq!(post(invalid).0, 400);
    }
    let boundary = 1024 * 1024;
    let mut bytes = vec![b'x'; boundary - 2];
    bytes.extend_from_slice(b"FaIlEd\ncontext\xff\nunrelated\n");
    bytes.extend_from_slice("failed\n".repeat(25).as_bytes());
    std::fs::write(&file, &bytes).unwrap();
    let first = search(json!({"search":"failed","ignore_case":true}));
    assert_eq!(first["hits"].as_array().unwrap().len(), 1);
    assert_eq!(first["hits"][0]["matched"], "FaIlEd");
    assert_eq!(first["hits"][0]["offset"], boundary - 2);
    assert_eq!(first["hits"][0]["after"], "\ncontext\u{fffd}");
    assert_eq!(first["next"], boundary + 4);
    assert_eq!(first["end"], bytes.len());
    assert_eq!(search(json!({"search":"failed"}))["hits"], json!([]));
    let page = |from: &Value| search(json!({"search":"failed","ignore_case":true,"from":from,"end":first["end"]}));
    let preview = search(json!({"search":"failed","from":first["next"],"limit":1}));
    assert_eq!(preview["hits"].as_array().unwrap().len(), 1);
    assert_eq!(preview["next"].as_u64().unwrap(), preview["hits"][0]["offset"].as_u64().unwrap() + 6);
    let resume = page(&preview["next"]);
    assert_eq!(resume["hits"].as_array().unwrap().len(), 24);
    assert_eq!(resume["hits"][0]["offset"].as_u64().unwrap(), preview["next"].as_u64().unwrap() + 1);
    let second = page(&first["next"]);
    assert_eq!(second["hits"].as_array().unwrap().len(), 24);
    std::fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(b"failed").unwrap();
    let third = page(&second["next"]);
    assert_eq!(third["hits"].as_array().unwrap().len(), 1);
    assert_eq!(third["next"], Value::Null);
    assert_eq!(post(json!({"search":"x","from":20,"end":10})).0, 409);
    std::fs::write(&file, "short").unwrap();
    assert_eq!(post(json!({"search":"x","end":first["end"]})).0, 409);
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&w.config, &file).unwrap();
    assert_eq!(post(json!({"search":"here"})).0, 404);
}

#[test]
fn billing_reviews_are_exclusive_and_consumed_even_on_fallback() {
    use common::fake_oracle::FakeOracle;
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeOracle::start(&dir.path().canonicalize().unwrap(), "RUNNING", 16., 32.);
    let config = fake
        .target("budget=38\noracle_allowance={ocpu_hours=3000,gb_hours=18000,ocpu_sku='B93297',memory_sku='B93298'}\n");
    let w = World::new(&config);
    let config = std::fs::read_to_string(&w.config).unwrap();
    assert!(w.run(&["hold", "vm"]).status.success());
    for flag in
        ["--submit", "--controls", "--approvals", "--probes", "--onboard", "--pairing", "--login-queue", "--demo"]
    {
        // A closed parent pipe also guarantees that a regression can't start a live server.
        let mut command = w.xt(&["ui", "--billing", flag, "--parent-stdin"]);
        let out = command.stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{flag}: {}", text(&out.stderr));
    }
    let open = || Console::launch(w.xt(&["ui", "--billing"]));
    let ui = open();
    let snapshot = || ui.json("/v1/snapshot");
    let state = snapshot();
    assert_eq!(state["billing"], true);
    for key in ["submit", "probes", "controls", "onboard", "approvals", "login_queue", "pairing"] {
        assert_eq!(state[key], false);
    }
    let review = |s: &Value| {
        s["targets"].as_array().unwrap().iter().find(|v| v["name"] == "vm").unwrap()["billing_review"].clone()
    };
    let tag = |s: &Value| format!("If-Match: \"{}\"\r\n", review(s)["revision"].as_str().unwrap());
    let r = review(&state);
    assert_eq!(r["pool"], "vm");
    assert_eq!(r["source"], "oracle");
    assert_eq!(r["month"], state["month"]);
    assert_eq!(r["account"].as_str().unwrap().len(), 12);
    assert!(r["origin"].as_str().unwrap().starts_with("http://127.0.0.1:"));
    assert!(!state.to_string().contains("oci-test-key"));
    assert!(
        state["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "here")
            .unwrap()
            .get("billing_review")
            .is_none()
    );
    let path = "/v1/targets/vm/refresh-usage";
    let original = tag(&state);
    let headers = format!("{}{original}", ui.headers());
    for other in [
        Console::open(&w, false),
        Console::open_mode(&w, false, true, true),
        Console::setup(&w),
        Console::launch(w.xt(&["ui", "--probes"])),
        Console::submit(&w),
    ] {
        let other_state = other.json("/v1/snapshot");
        assert_eq!(other_state["billing"], false);
        assert!(review(&other_state).is_null());
        assert_eq!(other.post(path, &format!("{}{original}", other.headers())), 403);
    }
    let other = open();
    assert_eq!(other.post(path, &format!("{}{original}", other.headers())), 409);
    assert_eq!(ui.post(path, &ui.auth()), 403);
    assert_eq!(ui.post(path, &ui.headers()), 428);
    assert_eq!(ui.post(path, &format!("{headers}{original}")), 428);
    assert_eq!(ui.post("/v1/targets/missing/refresh-usage", &headers), 404);
    assert_eq!(ui.post("/v1/targets/here/refresh-usage", &headers), 403);
    for action in ["unhold", "probe", "login"] {
        assert_eq!(ui.post(&format!("/v1/targets/vm/{action}"), &headers), 403);
    }
    std::fs::write(&w.config, format!("{config}\n# edited\n")).unwrap();
    assert_eq!(ui.post(path, &headers), 409);
    std::fs::write(&w.config, &config).unwrap();
    assert!(fake.calls().is_empty());
    fake.set(|v| v.usage=Some(vec![
        json!({"skuPartNumber":"B93297","resourceId":"external","computedQuantity":2000,"unit":"OCPU Per Hour"}),
        json!({"skuPartNumber":"disk","computedQuantity":200}),
        json!({"skuPartNumber":"B93298","resourceId":"external","computedQuantity":4000,"unit":"Gigabyte Per Hour"}),
    ]));
    let (status, body) = ui.post_body(path, "", &headers, false);
    assert_eq!(status, 200, "{body}");
    let result: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(result, json!({"version":1,"target":"vm","pool":"vm","month":state["month"],"current":true}));
    assert_eq!(ui.post(path, &headers), 409);
    let fresh = snapshot();
    assert_eq!(fresh["spending"]["oracle"]["vm"]["source"], "usage_api");
    assert_eq!(fresh["spending"]["oracle"]["vm"]["remaining"], 38.);
    assert_ne!(tag(&fresh), original);
    assert_eq!(fake.calls().len(), 2);
    fake.set(|v| v.usage = None);
    let next = format!("{}{}", ui.headers(), tag(&fresh));
    let (status, body) = ui.post_body(path, "", &next, false);
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["current"], false);
    assert_eq!(ui.post(path, &next), 409);
    let fallback = snapshot();
    assert_eq!(fallback["spending"]["oracle"]["vm"]["source"], "list_price");
    assert!(fallback["targets"].as_array().unwrap().iter().find(|t| t["name"] == "vm").unwrap()["hold"].is_string());
    assert_eq!(fake.calls().len(), 3);
    assert!(
        fake.seen
            .lock()
            .unwrap()
            .calls
            .iter()
            .all(|(method, path)| method == "POST" && path.starts_with("/20200107/usage"))
    );
    assert_eq!(fake.state(), "RUNNING");
}

#[test]
fn connection_requests_are_private_local_and_expire_with_the_grant() {
    let w = World::new("");
    let key = common::agent(&w, &["here"], 0);
    let original = std::fs::read(&w.config).unwrap();
    assert!(
        w.xt(&["connect", "tesser", "--set", "repo=team/build", "--request"])
            .env("XT_KEY", &key)
            .output()
            .unwrap()
            .status
            .success()
    );
    let read = Console::open(&w, false);
    assert_eq!(read.get("/v1/connections", "").0, 403);
    assert!(read.json("/v1/connections")["services"].as_array().unwrap().len() >= 30);
    assert!(read.json("/v1/snapshot").get("connection_requests").is_none());
    let requests = || Console::setup(&w).json("/v1/snapshot")["connection_requests"].clone();
    let pending = requests();
    assert_eq!(pending[0]["from"], "builder");
    assert_eq!(pending[0]["setup"]["service"], "tesser");
    assert!(!pending.to_string().contains(&key));
    std::fs::copy(w.root.join("revoke.json"), w.state.join("identity/roster-00000000000000000002.json")).unwrap();
    assert_eq!(requests(), serde_json::json!([]));
    assert_eq!(std::fs::read(&w.config).unwrap(), original);
}

#[test]
fn reviewed_connection_check_is_single_use_scoped_and_never_settles_an_oracle_session() {
    let dir = tempfile::tempdir().unwrap();
    let fake = common::fake_oracle::FakeOracle::start(&dir.path().canonicalize().unwrap(), "RUNNING", 16., 32.);
    let w = World::new(&fake.target("budget=38\n"));
    let session = w.state.join("machines/vm.json");
    std::fs::create_dir_all(session.parent().unwrap()).unwrap();
    let old =
        json!({"id":"overdue","started":10,"ocpus":16.0,"memory_gbs":32.0,"bound":20,"may_have_run":true}).to_string();
    std::fs::write(&session, &old).unwrap();
    let launch = || Console::launch(w.xt(&["ui", "--connections"]));
    let url = "/v1/targets/vm/test-connection";
    let tag = |ui: &Console| {
        let state = ui.json("/v1/snapshot");
        let row = state["targets"].as_array().unwrap().iter().find(|t| t["name"] == "vm").unwrap();
        assert_eq!(state["connections"], true);
        assert_eq!(row["connection_test"]["scope"], "Instance status access");
        assert!(!state.to_string().contains("oci-test-key"));
        format!("If-Match: \"{}\"\r\n", row["connection_test"]["revision"].as_str().unwrap())
    };
    let ui = launch();
    let rev = tag(&ui);
    assert!(fake.calls().is_empty());
    let onboard = Console::setup(&w);
    assert_eq!(onboard.post(url, &format!("{}{rev}", onboard.headers())), 403);
    assert_eq!(ui.post(url, &ui.headers()), 428);
    let another = launch();
    assert_eq!(another.post(url, &format!("{}{rev}", another.headers())), 409);
    let raw = std::fs::read_to_string(&w.config).unwrap();
    std::fs::write(&w.config, format!("{raw}\n# changed\n")).unwrap();
    assert_eq!(ui.post(url, &format!("{}{rev}", ui.headers())), 409);
    let ui = launch();
    let headers = format!("{}{}", ui.headers(), tag(&ui));
    assert!(fake.calls().is_empty());
    let (status, body) = ui.post_body(url, "", &headers, false);
    assert_eq!(status, 200, "{body}");
    let receipt: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(receipt["passed"], true);
    assert_eq!(ui.post(url, &headers), 409);
    assert_eq!(fake.calls(), ["GET"]);
    assert_eq!(fake.state(), "RUNNING");
    assert_eq!(std::fs::read_to_string(&session).unwrap(), old);
    let list = || {
        serde_json::from_slice::<Value>(&w.run(&["connections", "--json"]).stdout).unwrap()["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "vm")
            .unwrap()["last_check"]
            .clone()
    };
    assert_eq!(list(), receipt);
    std::fs::write(&w.config, format!("{raw}\n[targets.extra]\nkind='local'\n")).unwrap();
    assert_eq!(list(), receipt);
    std::fs::write(&w.config, raw.replace("test-1", "test-2")).unwrap();
    assert!(list().is_null());
    assert_eq!(fake.calls(), ["GET"]);
}

#[test]
fn connection_errors_keep_credentials_private_and_require_fresh_review() {
    let w = World::new(
        "[targets.ci]\nkind='github'\nrepo='team/builds'\nruns_on='linux'\napi_url='http://127.0.0.1:1/private-path'\ntoken_command='echo sentinel-secret >&2; exit 1'\n",
    );
    let ui = Console::launch(w.xt(&["ui", "--connections"]));
    let s = ui.json("/v1/snapshot");
    let row = s["targets"].as_array().unwrap().iter().find(|t| t["name"] == "ci").unwrap();
    assert_eq!(row["connection_test"]["origin"], "http://127.0.0.1:1");
    assert!(!s.to_string().contains("private-path"));
    let h = format!("{}If-Match: \"{}\"\r\n", ui.headers(), row["connection_test"]["revision"].as_str().unwrap());
    let path = "/v1/targets/ci/test-connection";
    let (status, body) = ui.post_body(path, "", &h, false);
    assert_eq!(status, 200);
    let r: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(r["passed"], false);
    assert!(r["hint"].as_str().unwrap().contains("workflow"));
    assert_eq!(ui.post(path, &h), 409);
    for output in
        [body, ui.json("/v1/snapshot").to_string(), std::fs::read_to_string(w.state.join("checked-ci.json")).unwrap()]
    {
        assert!(!output.contains("sentinel-secret"));
        assert!(!output.contains("private-path"));
    }
}

#[test]
fn discovery_requires_connections_and_accepts_no_urls_or_tokens() {
    let w = World::new("");
    let path = "/v1/onboarding/discover";
    let body = r#"{"service":"github","auth":"environment"}"#;
    let setup = Console::setup(&w);
    assert_eq!(setup.post_body(path, body, &setup.headers(), false).0, 403);
    let cloud = r#"{"service":"aws","source":"provider"}"#;
    assert_eq!(setup.post_body(path, cloud, &setup.headers(), false).0, 403);
    let mut cmd = w.xt(&["ui", "--connections"]);
    cmd.env_remove("GITHUB_TOKEN").env("PATH", &w.root);
    let ui = Console::launch(cmd);
    for invalid in [
        json!({"service":"aws","source":"never-echo"}),
        json!({"service":"aws","source":"provider","command":"never-echo"}),
        json!({"service":"aws","source":"provider","instance":"never-echo"}),
        json!({"service":"aws","source":"provider","inspect":"never-echo"}),
        json!({"service":"aws","source":"provider","auth":"never-echo"}),
        json!({"service":"ssh","source":"provider"}),
    ] {
        let (code, text) = ui.post_body(path, &invalid.to_string(), &ui.headers(), false);
        assert_eq!(code, 400);
        assert!(!text.contains("never-echo"));
    }
    for extra in ["token", "url", "command", "json"] {
        let mut val = json!({"service":"github","auth":"environment"});
        val[extra] = json!("never-echo");
        let (code, text) = ui.post_body(path, &val.to_string(), &ui.headers(), false);
        assert_eq!(code, 400);
        assert!(!text.contains("never-echo"));
    }
    let (code, text) = ui.post_body(path, body, &ui.headers(), false);
    assert_eq!(code, 400);
    assert!(text.contains("gh auth login"));
}

#[test]
fn managed_connections_require_fresh_member_review_and_never_expose_custom_config() {
    let w = World::new("");
    assert!(
        w.run(&[
            "connect",
            "aws",
            "--name",
            "worker",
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
    let before = std::fs::read_to_string(&w.config).unwrap();
    let preview = "/v1/onboarding/manage-preview";
    let apply = "/v1/onboarding/manage-apply";
    let setup = Console::setup(&w);
    let member = Console::launch(w.xt(&["ui", "--connections"]));
    let management = |ui: &Console| {
        let snapshot = ui.json("/v1/snapshot");
        let row = |name: &str| {
            snapshot["targets"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap()["management"].clone()
        };
        assert!(row("box").is_null());
        row("worker")
    };
    assert!(management(&setup).is_null());
    let current = management(&member);
    assert_eq!(current["setup"]["fields"]["host"], "builder");
    let request =
        json!({"target":"worker","revision":current["revision"],"change":{"action":"edit","fields":{"host":"second"}}})
            .to_string();
    assert_eq!(setup.post_body(preview, &request, &setup.headers(), false).0, 403);
    assert_eq!(member.post_body(preview, &request, &member.auth(), false).0, 403);
    assert_eq!(member.post_body(apply, &request, &member.headers(), false).0, 428);
    let other = Console::launch(w.xt(&["ui", "--connections"]));
    assert_eq!(other.post_body(preview, &request, &other.headers(), false).0, 400);
    let (code, text) = member.post_body(preview, &request, &member.headers(), false);
    assert_eq!(code, 200, "{text}");
    let plan: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(plan["after"]["fields"]["host"], "second");
    let headers = format!("{}If-Match: {}\r\n", member.headers(), plan["revision"]);
    assert_eq!(member.post_body(apply, &request.replace("second", "third"), &headers, false).0, 409);
    let disconnect =
        json!({"target":"worker","revision":current["revision"],"change":{"action":"disconnect"}}).to_string();
    assert_eq!(member.post_body(apply, &disconnect, &headers, false).0, 409);
    assert_eq!(std::fs::read_to_string(&w.config).unwrap(), before);
    let concurrent = format!("{before}\n# separate edit\n");
    std::fs::write(&w.config, &concurrent).unwrap();
    assert_eq!(member.post_body(apply, &request, &headers, false).0, 409);
    assert_eq!(std::fs::read_to_string(&w.config).unwrap(), concurrent);
    std::fs::write(&w.config, &before).unwrap();
    assert_eq!(member.post_body(apply, &request, &headers, false).0, 200);
    assert_eq!(member.post_body(apply, &request, &headers, false).0, 409);
    assert_eq!(management(&member)["setup"]["fields"]["host"], "second");
}

#[test]
fn runner_setup_download_and_signing_review_are_member_scoped() {
    let w = World::new("");
    assert!(
        w.run(&[
            "connect",
            "tesser",
            "--name",
            "checks",
            "--set",
            "repo=org/project",
            "--set",
            "auth=github-app",
            "--set",
            "client_id=Iv1.fixture"
        ])
        .status
        .success()
    );
    let workflow = "/v1/onboarding/github-workflow";
    let install = "/v1/targets/checks/app-installation";
    let target = |ui: &Console| {
        ui.json("/v1/snapshot")["targets"].as_array().unwrap().iter().find(|t| t["name"] == "checks").unwrap().clone()
    };
    for ui in [Console::open(&w, false), Console::setup(&w)] {
        assert!(target(&ui).get("app_review").is_none());
        assert_eq!(ui.get(workflow, &ui.auth()).0, 403);
        assert_eq!(ui.post(install, &ui.headers()), 403);
    }
    let launch = || Console::launch(w.xt(&["ui", "--connections"]));
    let ui = launch();
    let file = ui.json(workflow);
    assert_eq!(file["path"], ".github/workflows/xt.yml");
    assert_eq!(file["contents"], text(&w.run(&["setup", "github"]).stdout));
    assert_eq!(file["sha256"].as_str().unwrap().len(), 64);
    let t = target(&ui);
    let revision = &t["app_review"];
    assert_ne!(revision, &t["management"]["revision"]);
    assert_eq!(revision.as_str().unwrap().len(), 64);
    assert_eq!(ui.post(install, &ui.headers()), 428);
    assert_eq!(ui.post(install, &format!("{}If-Match: {}\r\n", ui.headers(), t["management"]["revision"])), 409);
    let other = launch();
    assert_eq!(other.post(install, &format!("{}If-Match: {revision}\r\n", other.headers())), 409);
    let raw = std::fs::read_to_string(&w.config).unwrap();
    std::fs::write(&w.config, raw.replace("Iv1.fixture", "Iv1.other")).unwrap();
    assert_eq!(ui.post(install, &format!("{}If-Match: {revision}\r\n", ui.headers())), 409);
    assert!(!w.repo.join(".github").exists());
}

#[test]
fn overflow_policy_requires_the_reviewed_destinations_and_current_configuration() {
    let w = World::new("");
    let ui = Console::setup(&w);
    let plan = ui.json(SHIMS);
    let view = Console::open(&w, false);
    let preview = "/v1/onboarding/overflow-preview";
    let apply = "/v1/onboarding/overflow-apply";
    let body = r#"{"targets":["box"],"after":"10s"}"#;
    let post = |ui: &Console, path: &str, data: &str, revision: &Value| {
        let headers = format!("{}If-Match: {}\r\n", ui.headers(), revision["revision"]);
        ui.post_body(path, data, &headers, false)
    };
    assert_eq!(post(&view, preview, body, &plan).0, 403);
    assert_eq!(ui.post_body(preview, body, &ui.headers(), false).0, 428);
    assert_eq!(post(&ui, preview, r#"{"targets":[],"move":true}"#, &plan).0, 400);
    assert_eq!(post(&ui, preview, r#"{"targets":["here"]}"#, &plan).0, 409);
    assert_eq!(post(&ui, apply, body, &plan).0, 409);
    let raw = std::fs::read_to_string(&w.config).unwrap();
    let (code, result) = post(&ui, preview, body, &plan);
    assert_eq!(code, 200, "{result}");
    let review: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(review["movement"], serde_json::json!(["box"]));
    assert_eq!(review["overflow"]["workers"][0]["host"], "builder@box");
    assert_eq!(review["overflow"]["after"], "10s");
    assert_eq!(post(&Console::setup(&w), apply, body, &review).0, 409);
    assert_eq!(post(&ui, apply, r#"{"targets":[]}"#, &review).0, 409);
    assert_eq!(post(&ui, apply, r#"{"targets":["box"],"after":"1s"}"#, &review).0, 409);
    assert_eq!(std::fs::read_to_string(&w.config).unwrap(), raw);
    let edited = raw.replace("builder@box", "other@box");
    std::fs::write(&w.config, &edited).unwrap();
    assert_eq!(post(&ui, apply, body, &review).0, 409);
    assert_eq!(post(&ui, preview, body, &plan).0, 409);
    assert_eq!(std::fs::read_to_string(&w.config).unwrap(), edited);
    let fresh: Value = serde_json::from_str(&post(&ui, preview, body, &ui.json(SHIMS)).1).unwrap();
    assert_eq!(post(&ui, apply, body, &fresh).0, 200);
    assert_eq!(post(&ui, apply, body, &fresh).0, 409);
    let saved = ui.json(SHIMS);
    assert_eq!(saved["movement"], review["movement"]);
    assert_eq!(saved["overflow"]["workers"][0]["host"], "other@box");
    assert!(saved["enabled"].is_null());
    assert!(!w.state.join("shims").exists());
    assert!(!w.host.join("helpers").exists());
}

#[test]
fn shim_capture_changes_only_the_reviewed_config_and_never_activates_shims() {
    let w = World::new("[intercept]\nmove=true\ntargets=['box']\n# existing comment\n");
    let ui = Console::setup(&w);
    let initial = ui.json(SHIMS);
    assert_eq!(initial["save_output"], false);
    assert_eq!(ui.shim_change(&initial, "capture_off").0, 409);
    assert_eq!(Console::setup(&w).shim_change(&initial, "capture_on").0, 409);
    let raw = std::fs::read_to_string(&w.config).unwrap();
    std::fs::write(&w.config, format!("{raw}# another edit\n")).unwrap();
    assert_eq!(ui.shim_change(&initial, "capture_on").0, 409);
    assert!(!std::fs::read_to_string(&w.config).unwrap().contains("save_output"));
    let current = ui.json(SHIMS);
    let (code, data) = ui.shim_change(&current, "capture_on");
    assert_eq!(code, 200);
    let updated: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(updated["save_output"], true);
    assert_eq!(updated["movement"], current["movement"]);
    assert!(updated["enabled"].is_null());
    assert_eq!(ui.shim_change(&current, "capture_on").0, 409);
    assert_eq!(ui.shim_change(&updated, "capture_off").0, 200);
    assert!(std::fs::read_to_string(&w.config).unwrap().contains("# another edit"));
    assert!(!w.state.join("shims").exists());
}

impl Console {
    fn activity(&self) -> u16 {
        self.post("/v1/activity", &format!("{}Origin: http://{}\r\n", self.auth(), self.host))
    }
    fn ended_within(&mut self, limit: Duration) -> bool {
        let until = std::time::Instant::now() + limit;
        while std::time::Instant::now() < until {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

#[test]
fn admin_console_ends_after_idle_time_and_only_a_post_counts_as_use() {
    let w = World::new("");
    let plain = Console::open_mode(&w, false, true, false);
    assert!(plain.json("/v1/snapshot")["expiry"].is_null());
    assert_eq!(plain.activity(), 404);
    let read = Console::open(&w, false);
    assert_eq!(read.activity(), 403);
    let mut ui = Console::launch(w.xt(&["ui", "--approvals", "--idle-timeout", "2", "--lifetime", "30"]));
    let first = ui.json("/v1/snapshot");
    let expiry = &first["expiry"];
    assert_eq!(expiry["idle_seconds"], 2);
    let at = first["at"].as_u64().unwrap();
    assert!((at + 28..=at + 30).contains(&expiry["deadline"].as_u64().unwrap()));
    assert_eq!(ui.post("/v1/activity", &ui.auth()), 403, "use needs the console origin");
    assert_eq!(ui.get("/v1/activity", &ui.auth()).0, 404);
    // Use keeps the console well past its idle limit.
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(ui.activity(), 200);
    }
    assert!(ui.child.try_wait().unwrap().is_none());
    let deadline = ui.json("/v1/snapshot")["expiry"]["idle_deadline"].as_u64().unwrap();
    assert!(deadline >= at + 4, "use moved the idle deadline");
    // An open event stream and snapshot polling are not use.
    let mut events = BufReader::new(ui.send("/v1/events", &ui.host, &ui.auth()));
    assert_eq!(snapshot(&mut events)["expiry"]["idle_seconds"], 2);
    let poll = std::thread::spawn({
        let (host, auth) = (ui.host.clone(), ui.auth());
        move || {
            for _ in 0..40 {
                let Ok(mut s) = TcpStream::connect(&host) else { return };
                let _ = write!(s, "GET /v1/snapshot HTTP/1.1\r\nHost: {host}\r\n{auth}\r\n");
                let _ = s.read_to_string(&mut String::new());
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
    assert!(ui.ended_within(Duration::from_secs(5)), "idle console kept running");
    poll.join().unwrap();
    let mut rest = String::new();
    let _ = events.read_to_string(&mut rest);
    assert!(TcpStream::connect(&ui.host).is_err());

    // Constant use still ends at the hard limit.
    let mut capped = Console::launch(w.xt(&["ui", "--probes", "--idle-timeout", "60", "--lifetime", "2"]));
    for _ in 0..3 {
        assert_eq!(capped.activity(), 200);
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(capped.ended_within(Duration::from_secs(4)), "console outlived its lifetime");
    assert!(w.xt(&["ui", "--demo", "--idle-timeout", "5"]).output().unwrap().status.code() == Some(2));
}

#[test]
fn a_broken_config_reaches_the_page_without_its_text_and_clears_when_fixed() {
    let w = World::new("");
    let ui = Console::open(&w, false);
    let good = std::fs::read_to_string(&w.config).unwrap();
    let mut events = BufReader::new(ui.send("/v1/events", &ui.host, &ui.auth()));
    assert_eq!(event(&mut events, "snapshot")["version"], 1);
    std::fs::write(&w.config, format!("{good}\n[targets.broken]\nkind = local-ghp_TOKENTEXT\n")).unwrap();
    let problem = event(&mut events, "problem");
    assert_eq!(problem["kind"], "config");
    assert_eq!(problem["file"], "targets.toml");
    let message = problem["message"].as_str().unwrap();
    let line = good.lines().count() + 3;
    assert!(message.starts_with(&format!("Line {line}, column 8: ")), "{message}");
    assert!(!message.contains("TOKENTEXT") && !message.contains(&*w.root.to_string_lossy()), "{message}");
    let (code, body) = ui.get("/v1/snapshot", &ui.auth());
    assert_eq!(code, 503);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), problem);
    // A file that parses but fails validation names the setting, not the path.
    std::fs::write(&w.config, format!("{good}\n[intercept]\ntargets = [\"elsewhere\"]\n")).unwrap();
    let invalid = loop {
        let next = event(&mut events, "problem");
        if next != problem {
            break next;
        }
    };
    assert!(invalid["message"].as_str().unwrap().contains("elsewhere"), "{invalid}");
    std::fs::remove_file(&w.config).unwrap();
    let missing = loop {
        let next = event(&mut events, "problem");
        if next != invalid {
            break next;
        }
    };
    let text = missing["message"].as_str().unwrap();
    assert!(text.starts_with("cannot read targets.toml: "), "{text}");
    std::fs::write(&w.config, good).unwrap();
    assert_eq!(event(&mut events, "snapshot")["targets"].as_array().unwrap().len(), 2);
}

// The console and the site share one palette. The console names every colour
// once, in :root, using values from site/src/style.css, so a change to either
// file fails here until the other follows. Only colours the site never shows,
// errors and terminal output, are the console's own.
#[test]
fn console_palette_matches_the_site() {
    const CONSOLE_ONLY: [&str; 4] = ["--red", "--ansi-blue", "--ansi-magenta", "--ansi-cyan"];
    fn uncomment(css: &str) -> String {
        let mut out = String::new();
        let mut rest = css;
        while let Some((before, after)) = rest.split_once("/*") {
            out.push_str(before);
            rest = after.split_once("*/").unwrap().1;
        }
        out + rest
    }
    // Declarations of each innermost rule, as (selector, property, value).
    fn declarations(css: &str) -> Vec<(String, String, String)> {
        let mut found = Vec::new();
        for block in css.split('}') {
            let Some((selector, body)) = block.rsplit_once('{') else { continue };
            let selector = selector.rsplit_once(['{', ';']).map_or(selector, |s| s.1).trim().to_owned();
            for part in body.split(';') {
                if let Some((property, value)) = part.split_once(':') {
                    found.push((selector.clone(), property.trim().to_owned(), value.trim().to_ascii_lowercase()));
                }
            }
        }
        found
    }
    fn colours(value: &str) -> Vec<String> {
        let mut found = Vec::new();
        for token in value.split(|c: char| !(c.is_ascii_alphanumeric() || c == '#' || c == '-')) {
            let hex = token
                .strip_prefix('#')
                .is_some_and(|h| [3, 4, 6, 8].contains(&h.len()) && h.chars().all(|c| c.is_ascii_hexdigit()));
            if hex || ["white", "black"].contains(&token) {
                found.push(token.to_owned());
            }
        }
        found
    }
    let console = declarations(&uncomment(include_str!("../src/api/app.css")));
    let site = declarations(&uncomment(include_str!("../site/src/style.css")));
    let site_colours: Vec<String> = site.iter().flat_map(|(_, _, value)| colours(value)).collect();
    let tokens: Vec<_> =
        console.iter().filter(|(selector, property, _)| selector == ":root" && property.starts_with("--")).collect();
    for (_, name, value) in site.iter().filter(|(selector, property, value)| {
        selector == ":root" && property.starts_with("--") && !colours(value).is_empty()
    }) {
        let ours = tokens.iter().find(|(_, property, _)| property == name).map(|(_, _, v)| v);
        assert_eq!(ours, Some(value), "the console's {name} must match the site's");
    }
    for (_, name, value) in &tokens {
        for colour in colours(value) {
            assert!(
                CONSOLE_ONLY.contains(&name.as_str()) || site_colours.contains(&colour),
                "{name}: {colour} is not a site colour. Take a value from site/src/style.css."
            );
        }
    }
    let loose: Vec<_> =
        console.iter().filter(|(selector, _, value)| selector != ":root" && !colours(value).is_empty()).collect();
    assert!(loose.is_empty(), "name these colours in :root first: {loose:?}");
}
