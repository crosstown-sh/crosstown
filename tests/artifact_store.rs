mod common;
use common::{World, text};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

fn run(w: &World, args: &[&str], exit: i32) -> String {
    let mut cmd = if let Some(dir) = std::env::var_os("XT_TEST_BINS") {
        let mut cmd = Command::new(std::path::Path::new(&dir).join("xt"));
        cmd.current_dir(&w.repo).env("XT_STATE_DIR", &w.state).env("XT_CONFIG", &w.config).args(args);
        cmd
    } else {
        w.xt(args)
    };
    let result = cmd.output().unwrap();
    let out = text(&result.stdout);
    let err = text(&result.stderr);
    assert_eq!(result.status.code(), Some(exit), "{args:?}: {out} {err}");
    for secret in ["X-Amz-", "TESTID", "test-signing-secret"] {
        assert!(!out.contains(secret) && !err.contains(secret), "leaked authorization");
    }
    if exit == 0 { out.trim().into() } else { err }
}

fn latest(w: &World) -> String {
    let rows: Value = serde_json::from_str(&run(w, &["ps", "--all", "--json"], 0)).unwrap();
    rows["runs"][0]["id"].as_str().unwrap().into()
}

fn world(endpoint: &str) -> World {
    let w = World::new("");
    let secret = w.root.join("secret");
    fs::write(&secret, "test-signing-secret\n").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    let targets = fs::read_to_string(&w.config).unwrap().replace("kind =", "artifact_store='archive'\nkind =");
    fs::write(
        &w.config,
        format!(
            r#"{targets}
[artifact_stores.archive]
endpoint = "{endpoint}"
region = "test-1"
access_key_id = "TESTID"
secret_file = "{}"
threshold_bytes = 4
"#,
            secret.display()
        ),
    )
    .unwrap();
    fs::write(w.host.join("artifact-stores"), format!("{endpoint}\n")).unwrap();
    w
}

#[derive(Default)]
struct Bucket {
    object: Vec<u8>,
    calls: Vec<String>,
    status: u16,
}

fn bucket() -> (World, Arc<Mutex<Bucket>>, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/test/prefix", listener.local_addr().unwrap());
    let server = Arc::new(Mutex::new(Bucket { status: 200, ..Default::default() }));
    let state = Arc::downgrade(&server);
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        while state.strong_count() > 0 {
            let Ok((socket, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            // Darwin inherits O_NONBLOCK from the listening socket.
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut conn = BufReader::new(socket);
            let mut header = String::new();
            while !header.ends_with("\r\n\r\n") {
                assert!(conn.read_line(&mut header).unwrap() > 0);
            }
            let line = header.lines().next().unwrap();
            let (path, query) = line.split_once('?').unwrap();
            assert!(query.contains("X-Amz-Credential=TESTID%2F") && query.contains("X-Amz-Signature="));
            let Some(state) = state.upgrade() else { break };
            let mut data = state.lock().unwrap();
            data.calls.push(path.to_owned());
            let body = if line.starts_with("PUT ") {
                assert!(header.to_ascii_lowercase().contains("if-none-match: *"));
                assert!(query.contains("host%3Bif-none-match"));
                let n: usize = header
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|s| s.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                data.object.resize(n, 0);
                conn.read_exact(&mut data.object).unwrap();
                &[][..]
            } else {
                assert!(line.starts_with("GET "));
                data.object.as_slice()
            };
            let socket = conn.get_mut();
            write!(
                socket,
                "HTTP/1.1 {} Response\r\nLocation: /redirect\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                data.status,
                body.len()
            )
            .unwrap();
            socket.write_all(body).unwrap();
        }
    });
    (world(&endpoint), server, endpoint)
}

#[test]
fn threshold_signed_receipt_download_cache_and_export() {
    for target in ["here", "box"] {
        let (w, server, endpoint) = bucket();
        run(&w, &["run", "-t", target, "--artifact", "one=a.txt", "--", "true"], 0);
        let small = latest(&w);
        assert!(server.lock().unwrap().calls.is_empty());
        assert!(run(&w, &["artifact", &small, "one"], 0).ends_with("/artifacts/one"));
        run(
            &w,
            &[
                "run",
                "-t",
                target,
                "--artifact",
                "one=a.txt",
                "--artifact",
                "two=d/out",
                "--",
                "mkdir d && printf x > d/out",
            ],
            0,
        );
        let id = latest(&w);
        assert_eq!(server.lock().unwrap().calls, [format!("PUT /test/prefix/{id}.zip")]);
        assert!(!w.repo.join("xt-out").join(&id).exists());
        let r: Value = serde_json::from_str(&run(&w, &["results", &id, "--json"], 0)).unwrap();
        assert!(r["artifact_root"].is_null());
        assert_eq!(r["report"]["object"]["location"], format!("{endpoint}/{id}.zip"));
        assert_eq!(r["report"]["object"]["bytes"], server.lock().unwrap().object.len());
        let signed: Value = serde_json::from_str(&run(&w, &["record", &id], 0)).unwrap();
        assert_eq!(signed["record"]["results"], r["report"]);
        run(&w, &["artifact", &id, "unknown"], 125);
        run(&w, &["artifact", &id, "two", "--out", "copy"], 0);
        assert_eq!(fs::read(w.repo.join("copy/d/out")).unwrap(), b"x");
        let dir = run(&w, &["artifact", &id, "one"], 0);
        assert_eq!(fs::read(format!("{dir}/a.txt")).unwrap(), b"a1\n");
        assert_eq!(
            server.lock().unwrap().calls,
            [format!("PUT /test/prefix/{id}.zip"), format!("GET /test/prefix/{id}.zip")]
        );
        fs::write(format!("{dir}/a.txt"), "boo").unwrap();
        assert!(run(&w, &["artifact", &id, "one"], 125).contains("digest mismatch"));
    }
}

#[test]
fn upload_failure_preserves_exit_no_redirect_or_inline_retry() {
    for (status, exit) in [(307, 125), (412, 17)] {
        let (w, server, _) = bucket();
        server.lock().unwrap().status = status;
        let command = if exit == 17 { "printf data > output; exit 17" } else { "printf data > output" };
        let err = run(&w, &["run", "-t", "box", "--artifact", "one=output", "--", command], exit);
        assert!(err.contains(&format!("HTTP {status}")), "{err}");
        assert_eq!(server.lock().unwrap().calls.len(), 1);
        assert!(!w.repo.join("xt-out").exists());
    }
}

#[test]
fn corrupted_object_and_changed_endpoint_cannot_publish() {
    let (w, server, endpoint) = bucket();
    run(&w, &["run", "-t", "here", "--artifact", "one=output", "--", "printf data > output"], 0);
    let id = latest(&w);
    let args = ["artifact", &id, "one", "--out", "copy"];
    let original = fs::read_to_string(&w.config).unwrap();
    fs::write(&w.config, original.replace(&endpoint, &format!("{endpoint}x"))).unwrap();
    assert!(run(&w, &args, 125).contains("location has changed"));
    fs::write(&w.config, original).unwrap();
    assert_eq!(server.lock().unwrap().calls.len(), 1);
    server.lock().unwrap().object[0] ^= 1;
    assert!(run(&w, &args, 125).contains("digest mismatch"));
    assert!(!w.repo.join("copy").exists());
    server.lock().unwrap().object[0] ^= 1;
    run(&w, &args, 0);
}

#[test]
fn worker_and_key_checks_precede_execution() {
    let w = world("https://store.example.invalid/mybucket");
    fs::write(w.host.join("artifact-stores"), "https://store.example.invalid/other\n").unwrap();
    run(&w, &["run", "-t", "box", "--artifact", "one=marker", "--", "touch marker"], 125);
    assert!(!w.src(1).join("marker").exists());
    fs::set_permissions(w.root.join("secret"), fs::Permissions::from_mode(0o644)).unwrap();
    let err = run(&w, &["run", "-t", "here", "--artifact", "one=marker", "--", "touch marker"], 125);
    assert!(err.contains("private to its owner"), "{err}");
    assert!(!w.repo.join("marker").exists());
    run(&w, &["run", "-t", "here", "--", "true"], 0);
}

#[test]
fn enforces_store_budget_before_upload() {
    let (w, server, _) = bucket();
    fs::File::create(w.repo.join("large")).unwrap().set_len((1 << 30) + 1).unwrap();
    let err = run(&w, &["run", "-t", "here", "--artifact", "a=large", "--", "true"], 125);
    assert!(err.contains("1 GiB"), "{err}");
    assert!(server.lock().unwrap().calls.is_empty());
}

#[test]
#[ignore = "streams a 129 MiB ZIP through the loopback bucket"]
fn beyond_inline_limit() {
    let (w, server, _) = bucket();
    run(
        &w,
        &["run", "-t", "box", "--artifact", "one=big", "--", "dd if=/dev/zero of=big bs=1048576 count=129 2>/dev/null"],
        0,
    );
    let id = latest(&w);
    let dir = run(&w, &["artifact", &id, "one"], 0);
    assert_eq!(fs::metadata(format!("{dir}/big")).unwrap().len(), 129 << 20);
    assert_eq!(server.lock().unwrap().calls.len(), 2);
    assert!(!w.repo.join("xt-out").exists());
}

#[test]
fn unsafe_endpoints_are_refused_before_use() {
    for url in [
        "http://store.example.invalid",
        "https://user@store.example.invalid",
        "https://store.example.invalid/../b",
        "https://store.example.invalid/b%2Fc",
        "https://store.example.invalid?x=1",
    ] {
        let w = world(url);
        run(&w, &["run", "-t", "here", "--", "touch marker"], 125);
        assert!(!w.repo.join("marker").exists());
    }
}
