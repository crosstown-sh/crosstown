mod common;

use std::{
    io::Write,
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
};

use common::{
    World,
    fake_github::{json_reply, read_request, respond},
    text,
};
use serde_json::{Value, json};

const TOKEN: &str = "ccipat_test_token_123";

#[derive(Default)]
struct Oauth {
    registrations: u32,
    challenge: String,
    redirect: String,
    /// How the authorize step answers: "ok", "wrong-state" or "denied".
    mode: String,
}

fn unpct(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(if b[i] == b'+' { b' ' } else { b[i] });
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn params(q: &str) -> Vec<(String, String)> {
    q.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (unpct(k), unpct(v))).collect()
}

fn get(p: &[(String, String)], k: &str) -> String {
    p.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone()).unwrap_or_default()
}

fn s256(v: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, v.as_bytes());
    let abc = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in d.as_ref().chunks(3) {
        let n = chunk.iter().fold(0u32, |acc, b| (acc << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            out.push(abc[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// A fake of CircleCI's OAuth endpoints and its API's /me.
fn start(mode: &str) -> (String, Arc<Mutex<Oauth>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(Mutex::new(Oauth { mode: mode.into(), ..Default::default() }));
    let s = Arc::clone(&state);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Some(req) = read_request(&mut stream) else { continue };
            let (path, query) = req.path.split_once('?').unwrap_or((req.path.as_str(), ""));
            let mut g = s.lock().unwrap();
            match (req.method.as_str(), path) {
                ("POST", "/oauth/register") => {
                    let body: Value = serde_json::from_slice(&req.body).unwrap();
                    assert_eq!(body["grant_types"], json!(["authorization_code"]));
                    g.registrations += 1;
                    g.redirect = body["redirect_uris"][0].as_str().unwrap().to_string();
                    json_reply(&mut stream, 201, json!({"client_id": "cid-1", "token_endpoint_auth_method": "none"}));
                }
                ("GET", "/oauth/authorize") => {
                    let p = params(query);
                    assert_eq!(get(&p, "client_id"), "cid-1");
                    assert_eq!(get(&p, "code_challenge_method"), "S256");
                    if g.registrations == 0 {
                        assert_eq!(get(&p, "scope"), "run read:jobs");
                        g.redirect = get(&p, "redirect_uri");
                        assert!(g.redirect.starts_with("http://127.0.0.1:"));
                    }
                    assert_eq!(get(&p, "redirect_uri"), g.redirect);
                    g.challenge = get(&p, "code_challenge");
                    let back = match g.mode.as_str() {
                        "stray-first" => {
                            // A stale tab's callback first, its request split across two writes.
                            let hostport =
                                g.redirect.trim_start_matches("http://").split('/').next().unwrap().to_string();
                            let mut c = std::net::TcpStream::connect(&hostport).unwrap();
                            c.write_all(b"GET /callback?code=stale&sta").unwrap();
                            std::thread::sleep(std::time::Duration::from_millis(150));
                            c.write_all(b"te=someone-else HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
                            let mut answer = String::new();
                            let _ = std::io::Read::read_to_string(&mut c, &mut answer);
                            assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
                            format!("{}?code=code-1&state={}", g.redirect, get(&p, "state"))
                        }
                        "denied" => format!("{}?error=access_denied&state={}", g.redirect, get(&p, "state")),
                        _ => format!("{}?code=code-1&state={}", g.redirect, get(&p, "state")),
                    };
                    respond(&mut stream, 302, &[("Location", back)], b"");
                }
                ("POST", "/oauth/token") => {
                    let p = params(&String::from_utf8_lossy(&req.body));
                    let ok = get(&p, "grant_type") == "authorization_code"
                        && get(&p, "code") == "code-1"
                        && get(&p, "client_id") == "cid-1"
                        && get(&p, "redirect_uri") == g.redirect
                        && s256(&get(&p, "code_verifier")) == g.challenge;
                    if ok && g.mode == "redirect" {
                        respond(&mut stream, 307, &[("Location", "/wrong".into())], b"");
                    } else if ok && g.mode == "expired" {
                        json_reply(
                            &mut stream,
                            200,
                            json!({"access_token":TOKEN,"token_type":"Bearer","expires_in":0}),
                        );
                    } else if ok {
                        json_reply(
                            &mut stream,
                            200,
                            json!({"access_token": TOKEN, "token_type": "Bearer", "expires_in": 7776000}),
                        );
                    } else {
                        json_reply(&mut stream, 400, json!({"error": "invalid_grant"}));
                    }
                }
                ("GET", "/api/v2/me") => {
                    let ok = req.headers.iter().any(|(k, v)| k == "circle-token" && v == TOKEN);
                    json_reply(&mut stream, if ok { 200 } else { 401 }, json!({"login": "tester"}));
                }
                _ => json_reply(&mut stream, 404, json!({})),
            }
        }
    });
    (url, state)
}

fn login(w: &World, url: &str, store: &Path) -> Output {
    let browser = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-browser");
    client(
        w,
        &[
            "login",
            "circleci",
            "--port",
            "0",
            "--store",
            &format!("cat > '{}'", store.display()),
            "--oauth-url",
            &format!("{url}/oauth"),
            "--api-url",
            &format!("{url}/api/v2"),
            "--browser",
            browser.to_str().unwrap(),
        ],
    )
    .output()
    .unwrap()
}

#[test]
fn signs_in_through_the_browser_and_hands_the_token_to_the_store() {
    let w = World::new("");
    let (url, state) = start("ok");
    let kept = w.root.join("kept");
    let o = login(&w, &url, &kept);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), TOKEN);
    let said = format!("{}{}", text(&o.stdout), text(&o.stderr));
    assert!(said.contains("signed in to CircleCI as tester"), "{said}");
    assert!(!said.contains(TOKEN), "the token is never printed: {said}");
    assert_eq!(state.lock().unwrap().registrations, 1);
}

#[test]
fn a_stray_callback_is_turned_away_and_the_real_one_signs_in() {
    let w = World::new("");
    let (url, _) = start("stray-first");
    let kept = w.root.join("kept");
    let o = login(&w, &url, &kept);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), TOKEN);
}

#[test]
fn a_refusal_in_the_browser_is_an_answer() {
    let w = World::new("");
    let (url, _) = start("denied");
    let o = login(&w, &url, &w.root.join("kept"));
    assert_eq!(o.status.code(), Some(125));
    assert!(text(&o.stderr).contains("didn't sign you in: access_denied"), "{}", text(&o.stderr));
}

fn client(w: &World, args: &[&str]) -> Command {
    if let Some(root) = std::env::var_os("XT_TEST_BINS") {
        let mut c = Command::new(Path::new(&root).join("xt"));
        c.args(args)
            .current_dir(&w.repo)
            .env("XT_STATE_DIR", &w.state)
            .env("XT_CONFIG", &w.config)
            .stdin(Stdio::null());
        c
    } else {
        w.xt(args)
    }
}

fn configured(oauth: Option<&str>, kind: &str) -> World {
    let w = World::new("");
    let root = w.root.display();
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let tests = tests.display();
    let mut cfg = std::fs::read_to_string(&w.config).unwrap();
    cfg.push_str(&format!(
        r#"
[providers.studio.login]
helper=["/usr/bin/python3","{tests}/fake-login-store.py","{root}"]
"#
    ));
    if kind != "github" {
        cfg.push_str("token_env='STUDIO_AUTH'\n");
    }
    if let Some(url) = oauth {
        cfg.push_str(&format!(
            r#"
[providers.studio.login.oauth]
client_id="cid-1"
authorize_url="{url}/oauth/authorize"
token_url="{url}/oauth/token"
scopes=["run","read:jobs"]
"#
        ));
    }
    match kind {
        "executor" => cfg.push_str(&format!(
            r#"
[providers.studio.executor]
account="demo"
runtime="container"
env=["STUDIO_AUTH"]
protocol=["/usr/bin/python3","{tests}/fake-executor.py","{root}"]
[targets.jobs]
offer.size="medium"
"#
        )),
        "external" => cfg.push_str(&format!(
            r#"
[providers.studio.machine]
account="test"
env=["STUDIO_AUTH"]
protocol=["/usr/bin/python3","{tests}/fake-machine.py","{root}"]
[targets.jobs]
work_dir="{root}/rental"
user="builder"
ssh=["{tests}/fake-ssh"]
offer.size="large; echo $(false)"
"#
        )),
        "github" => cfg.push_str("[targets.jobs]\nrepo='test/private'\nruns_on='ubuntu-latest'\n"),
        _ => unreachable!(),
    }
    cfg.push_str(&format!("kind='{kind}'\nprovider='studio'\nmax_job_minutes=10\nincluded_minutes=30\nauto=false\n"));
    std::fs::write(&w.config, cfg).unwrap();
    w
}

fn invoke(w: &World, args: &[&str], input: Option<&str>, expected: i32) -> Output {
    let mut c = client(w, args);
    c.env("STUDIO_AUTH", "stale-value").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    if let Some(value) = input {
        child.stdin.take().unwrap().write_all(value.as_bytes()).unwrap();
    }
    let o = child.wait_with_output().unwrap();
    let output = format!("{} {}", text(&o.stdout), text(&o.stderr));
    assert!(!output.contains(TOKEN) && !output.contains("fixture-credential"));
    assert_eq!(o.status.code(), Some(expected), "{output}");
    o
}

fn authorize(w: &World, status: i32) -> Output {
    let browser = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-browser");
    invoke(w, &["login", "studio", "--port", "0", "--browser", browser.to_str().unwrap(), "--json"], None, status)
}

fn entries(w: &World) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(&w.root)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("fixture-"))
        .map(|e| e.path())
        .collect()
}

#[test]
fn configured_pkce_stores_a_scoped_token_and_rechecks_expiry() {
    let (url, provider) = start("stray-first");
    let w = configured(Some(&url), "external");
    let out = authorize(&w, 0);
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["method"], "oauth");
    assert_eq!(result["status"], "stored");
    assert!(result["expires_at"].is_u64());
    assert_eq!(provider.lock().unwrap().registrations, 0);
    let stored = entries(&w);
    assert_eq!(stored.len(), 1);
    let mut entry: Value = serde_json::from_slice(&std::fs::read(&stored[0]).unwrap()).unwrap();
    assert_eq!(entry["token"], TOKEN);
    invoke(&w, &["login", "studio", "--status", "--json"], None, 0);
    std::fs::write(w.root.join("check-login"), "").unwrap();
    let r = invoke(&w, &["run", "-t", "jobs", "--no-source", "--", "test -z \"$STUDIO_AUTH\" && echo done"], None, 0);
    assert_eq!(text(&r.stdout), "done\n");
    entry["expires"] = json!(1);
    std::fs::write(&stored[0], serde_json::to_vec(&entry).unwrap()).unwrap();
    let expired = invoke(&w, &["login", "studio", "--status", "--json"], None, 1);
    let info: Value = serde_json::from_slice(&expired.stdout).unwrap();
    assert_eq!(info["status"], "expired");
    assert_eq!(info["expires_at"], 1);
    let events = std::fs::read(w.root.join("calls")).unwrap();
    invoke(&w, &["run", "-t", "jobs", "--no-source", "--", "false"], None, 125);
    assert_eq!(std::fs::read(w.root.join("calls")).unwrap(), events);
    invoke(&w, &["login", "studio", "--forget"], None, 0);
    assert!(entries(&w).is_empty());
}

#[test]
fn configured_oauth_refusals_never_store_a_credential() {
    for mode in ["denied", "redirect", "expired"] {
        let (url, _) = start(mode);
        let w = configured(Some(&url), "github");
        authorize(&w, 125);
        assert!(entries(&w).is_empty());
        assert!(!w.root.join("helper-events").exists());
    }
}

#[test]
fn catalogue_offers_reach_both_adapters_and_only_advance_on_capacity() {
    for machine in [false, true] {
        let w = World::new("");
        let mut args = vec![
            "connect",
            if machine { "external" } else { "executor" },
            "--name",
            "jobs",
            "--set",
            "adapter=/fixture",
            "--set",
            "token_env=STUDIO_AUTH",
            "--set",
            "included_minutes=30",
            "--set",
            "max_job_minutes=10",
            "--set",
            "minute_rate=2",
            "--set",
            "minimum_minutes=12",
            "--set",
            "offer=size=full|size=medium|size=last",
            "--json",
        ];
        if machine {
            args.extend([
                "--set",
                "account=test",
                "--set",
                "user=builder",
                "--set",
                "work_dir=/srv/xt",
                "--set",
                "platform=linux-arm64",
                "--set",
                "host_keys=provider",
                "--set",
                "watchdog=required",
                "--set",
                "watchdog_xtd=/opt/crosstown/xtd",
                "--set",
                "watchdog_socket=/var/lib/xt-watch/beat",
            ]);
        } else {
            args.extend(["--set", "account=demo", "--set", "runtime=container"]);
        }
        let receipt: Value = serde_json::from_slice(&invoke(&w, &args, None, 0).stdout).unwrap();
        let limits = &receipt["targets"][0]["adapter_limits"];
        assert_eq!(limits["maximum_reservation"], 24.0);
        if machine {
            assert_eq!(limits["machine"]["watchdog"], true);
            assert_eq!(limits["machine"]["pinned_ssh"], true);
        }
        assert!(!w.root.join("calls").exists());

        // Substitute only the local credential store and test executable.
        // Leave the generated offers, runtime and billing policy intact.
        let mut cfg: toml::Table = toml::from_str(&std::fs::read_to_string(&w.config).unwrap()).unwrap();
        let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let script = |name: &str| {
            toml::Value::try_from([
                "/usr/bin/python3".to_owned(),
                tests.join(name).display().to_string(),
                w.root.display().to_string(),
            ])
            .unwrap()
        };
        let provider = cfg.get_mut("providers").unwrap().get_mut("adapter-jobs").unwrap();
        provider["login"].as_table_mut().unwrap().insert("helper".into(), script("fake-login-store.py"));
        if machine {
            provider["machine"]["protocol"] = script("fake-machine.py");
            std::fs::write(w.root.join("fault"), "sold-out").unwrap();
        } else {
            provider["executor"]["protocol"] = script("fake-executor.py");
        }
        std::fs::write(&w.config, toml::to_string(&cfg).unwrap()).unwrap();
        invoke(&w, &["login", "adapter-jobs", "--token-stdin"], Some("fixture-credential"), 0);
        let report = invoke(&w, &["check-connection", "jobs", "--json"], None, 0);
        let checked: Value = serde_json::from_slice(&report.stdout).unwrap();
        assert_eq!(checked["passed"], true);
        assert_eq!(
            checked["offer_available"],
            if machine { json!([false, false, false]) } else { json!([false, true, true]) }
        );
        let listed: Value = serde_json::from_slice(&invoke(&w, &["connections", "--json"], None, 0).stdout).unwrap();
        let last = listed["targets"].as_array().unwrap().iter().find(|t| t["name"] == "jobs").unwrap();
        assert_eq!(last["last_check"], checked);
        assert_eq!(
            std::fs::read_to_string(w.root.join("calls")).unwrap().lines().collect::<Vec<_>>(),
            ["list", "list", "list"]
        );
        let result = invoke(&w, &["run", "-t", "jobs", "--", "echo selected"], None, if machine { 125 } else { 0 });
        let calls = std::fs::read_to_string(w.root.join("calls")).unwrap();
        let id = std::fs::read_dir(w.state.join("runs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .into_string()
            .unwrap();
        let record = invoke(&w, &["record", &id], None, 0);
        let row: Value = serde_json::from_slice(&record.stdout).unwrap();
        let selection = &row["record"]["provider"];
        if machine {
            assert_eq!(calls.lines().collect::<Vec<_>>(), ["list"; 6]);
            assert_eq!(
                std::fs::read_to_string(w.root.join("offers")).unwrap().lines().collect::<Vec<_>>(),
                ["full", "medium", "last", "full", "medium", "last"]
            );
            assert_eq!(selection["unavailable_offers"], json!([0, 1, 2]));
        } else {
            assert_eq!(text(&result.stdout).trim(), "selected");
            assert_eq!(calls.lines().filter(|&s| s == "submit").count(), 1);
            assert_eq!(selection["unavailable_offers"], json!([0]));
            assert_eq!(selection["executor"]["offer_index"], 1);
            assert_eq!(row["record"]["charge"]["billed_minutes"], limits["maximum_reservation"]);
        }
    }
}

#[test]
fn configured_token_reaches_only_the_adapter_and_no_ambient_fallback() {
    let w = configured(None, "executor");
    let args = ["login", "studio", "--token-stdin", "--json"];
    let status = ["login", "studio", "--status", "--json"];
    invoke(&w, &status, None, 1);
    for bad in ["", "one\ntwo", "header\nname: value", " token", "other value"] {
        invoke(&w, &args, Some(bad), 125);
    }
    invoke(&w, &args, Some("fixture-credential\r\n"), 0);
    invoke(&w, &status, None, 0);
    let r = invoke(&w, &["run", "-t", "jobs", "--", "echo from-provider"], None, 0);
    assert!(text(&r.stdout).contains("from-provider"));
    let config = std::fs::read_to_string(&w.config).unwrap();
    for changed in [
        config.replace("account=\"demo\"", "account=\"different\""),
        config.replace("fake-executor.py", "different.py"),
    ] {
        std::fs::write(&w.config, changed).unwrap();
        invoke(&w, &status, None, 1);
    }
    std::fs::write(&w.config, config).unwrap();
    invoke(&w, &["login", "studio", "--forget"], None, 0);
    invoke(&w, &status, None, 1);
    assert!(entries(&w).is_empty());
}

#[test]
fn configured_login_rejects_ambiguous_sources_and_unsafe_endpoints() {
    let w = configured(Some("https://auth.example"), "github");
    let cfg = std::fs::read_to_string(&w.config).unwrap();
    for changed in [
        cfg.replace("https://auth.example", "http://auth.example"),
        cfg.replace("https://auth.example", "https://user@auth.example"),
        cfg.replace("/oauth/token", "/oauth/token?secret=123"),
        cfg.replace("/oauth/authorize", "/oauth/authorize#fragment"),
        cfg.replace("client_id=", "client_secret="),
        cfg.replace("kind='github'", "kind='github'\ntoken_env='GITHUB_TOKEN'"),
        cfg.replace("kind='github'", "kind='github'\napi_url='https://different.example'"),
        cfg.replace("kind='github'", "kind='github'\npush_url='https://different.example/repository'"),
    ] {
        std::fs::write(&w.config, changed).unwrap();
        invoke(&w, &["login", "studio", "--status"], None, 125);
    }
    assert!(!w.root.join("helper-events").exists());
}

#[test]
fn configured_credentials_are_preserved_during_jobs_and_lost_receipts() {
    let w = configured(None, "external");
    let login = ["login", "studio", "--token-stdin"];
    let forget = ["login", "studio", "--forget"];
    invoke(&w, &login, Some(TOKEN), 0);
    std::fs::write(w.root.join("check-login"), "").unwrap();
    std::fs::write(w.root.join("fault"), "lost-release").unwrap();
    let mut job = client(
        &w,
        &[
            "run",
            "-t",
            "jobs",
            "--no-source",
            "--",
            "touch live; for i in {1..120}; do test ! -f finish || exit 0; sleep .1; done; exit 1",
        ],
    )
    .stdout(Stdio::null())
    .spawn()
    .unwrap();
    let src = w.root.join("rental/machine/s1/machine");
    common::wait_until("remote command started", || src.join("live").is_file());
    invoke(&w, &login, Some("replacement"), 125);
    invoke(&w, &forget, None, 125);
    assert_eq!(
        std::fs::read_to_string(w.root.join("helper-events")).unwrap().lines().filter(|v| *v == "store").count(),
        1
    );
    std::fs::write(src.join("finish"), "").unwrap();
    assert!(job.wait().unwrap().success());
    invoke(&w, &forget, None, 125);
    invoke(&w, &login, Some(TOKEN), 0);
    invoke(&w, &["reconcile"], None, 0);
    invoke(&w, &forget, None, 0);
}

#[test]
fn configured_login_change_only_blocks_admission_on_that_provider() {
    let w = configured(None, "executor");
    std::fs::write(w.root.join("slow-store"), "").unwrap();
    let mut updating = client(&w, &["login", "studio", "--token-stdin"]).stdin(Stdio::piped()).spawn().unwrap();
    updating.stdin.take().unwrap().write_all(b"fixture-credential").unwrap();
    common::wait_until("helper storing", || w.root.join("storing").exists());
    invoke(&w, &["left", "jobs"], None, 1);
    invoke(&w, &["run", "-t", "here", "--no-source", "--", "true"], None, 0);
    assert!(!w.root.join("calls").exists());
    std::fs::write(w.root.join("proceed"), "").unwrap();
    assert!(updating.wait().unwrap().success());
    invoke(&w, &["left", "jobs"], None, 0);
}

#[test]
fn configured_login_never_prints_a_wrong_store_response_or_passes_it_to_an_adapter() {
    let w = configured(None, "external");
    invoke(&w, &["login", "studio", "--token-stdin"], Some(TOKEN), 0);
    let path = entries(&w).pop().unwrap();
    let mut data: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    data["account"] = json!("another-provider");
    std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
    invoke(&w, &["login", "studio", "--status"], None, 1);
    invoke(&w, &["run", "-t", "jobs", "--no-source", "--", "false"], None, 125);
    assert!(!w.root.join("calls").exists());
}
