//! Exercise a shipped tray against a synthetic console on this machine.
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::{Child, Command, Output, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(20);
const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn client() -> Command {
    let mut cmd =
        Command::new(std::env::var_os("XT_TEST_TRAY").unwrap_or_else(|| env!("CARGO_BIN_EXE_xt-tray").into()));
    cmd.env_remove("XT_KEY").stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

fn finish(mut child: Child) -> Output {
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("client timed out");
        }
        sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    for bytes in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains(KEY));
    }
    out
}

fn pipe(mut cmd: Command, link: &str, flag: &str) -> Output {
    let mut child = cmd.args(["--connect", flag]).stdin(Stdio::piped()).spawn().unwrap();
    let _ = writeln!(child.stdin.take().unwrap(), "{link}\r");
    finish(child)
}

#[test]
fn invalid_links_and_agent_credentials_are_refused() {
    for url in ["http://localhost:1234", "http://192.0.2.1:1234", "http://127.0.0.1:0"] {
        let out = pipe(client(), &format!("{url}/#{KEY}"), "--check");
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("loopback"));
    }
    let mut agent = client();
    agent.env("XT_KEY", "test-only");
    let out = pipe(agent, &format!("http://127.0.0.1:1/#{KEY}"), "--check");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("agent credentials"));
}

fn exercise(flag: &str, demo: bool, redirect: bool) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let link = format!("{base}/#{KEY}");
    let flag_is_smoke = flag == "--smoke";
    let server = std::thread::spawn(move || {
        let start = Instant::now();
        let mut count = 0;
        while count < if demo && flag_is_smoke { 2 } else { 1 } {
            assert!(start.elapsed() < TIMEOUT, "no snapshot request");
            let (mut stream, _) = match listener.accept() {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    sleep(Duration::from_millis(10));
                    continue;
                }
                other => other.unwrap(),
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut lines = BufReader::new(&stream).lines().map(Result::unwrap).take_while(|s| !s.is_empty());
            assert!(lines.next().unwrap().starts_with("GET /v1/snapshot HTTP/"));
            assert!(lines.any(|line| {
                line.split_once(':').is_some_and(|(k, v)| {
                    k.eq_ignore_ascii_case("authorization") && v.trim() == format!("Bearer {KEY}")
                })
            }));
            let body = serde_json::json!({"version":1, "demo":demo, "leases":[], "targets":[],
                "runs":[{"id":"demo-1","state":"running","class":"test","workspace":"sample","target":"box"}]})
            .to_string();
            let status = if redirect { format!("302 Found\r\nLocation: {base}/unexpected") } else { "200 OK".into() };
            write!(stream,"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
            count += 1;
        }
    });
    let output = pipe(client(), &link, flag);
    server.join().unwrap();
    output
}

#[test]
#[ignore = "requires loopback"]
fn attached_snapshot_and_refusals() {
    let out = exercise("--check", true, false);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("Crosstown · Demo · 1 running") && text.contains("sample · test"));
    let out = exercise("--check", true, true);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("HTTP 302"));
    let out = exercise("--smoke", false, false);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("requires a demo"));
}

#[test]
#[ignore = "requires an interactive desktop and loopback"]
fn attached_native_menu() {
    let out = exercise("--smoke", true, false);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Native demo menu created"));
}

#[cfg(windows)]
#[test]
#[ignore = "requires an interactive Windows desktop"]
fn masked_dialog_and_cancel() {
    use std::ptr::null_mut;
    use windows_sys::{Win32::UI::WindowsAndMessaging::*, core::w};
    let mut child = client().spawn().unwrap();
    let start = Instant::now();
    while start.elapsed() < TIMEOUT && child.try_wait().unwrap().is_none() {
        sleep(Duration::from_millis(50));
        // SAFETY: inspect only our child's live dialog. The posted close message carries no pointers.
        unsafe {
            let mut hwnd = null_mut();
            loop {
                hwnd = FindWindowExW(null_mut(), hwnd, w!("#32770"), w!("Crosstown"));
                if hwnd.is_null() {
                    break;
                }
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, &mut pid);
                if pid != child.id() {
                    continue;
                }
                let edit = GetDlgItem(hwnd, 1001);
                if edit.is_null() {
                    continue;
                }
                let masked = GetWindowLongW(edit, GWL_STYLE) & ES_PASSWORD != 0;
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
                let result = finish(child);
                assert!(masked && result.status.success());
                return;
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("no connection dialog");
}
