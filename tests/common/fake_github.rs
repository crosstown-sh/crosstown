//! A fake GitHub: the REST calls xt makes, and a runner that runs the real
//! workflow step script against a local bare repository standing in for the
//! runs repository.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};

pub const TOKEN: &str = "test-token";

#[derive(Default)]
pub struct Seen {
    pub app_checks: usize,
    pub token_requests: Vec<Value>,
    pub bills: Vec<String>,
    pub dispatches: Vec<Value>,
    pub cancels: Vec<u64>,
    /// Requests to blob storage that carried a credential.
    pub blob_with_auth: u32,
    /// Kept files a job got as its input: (the GitHub run that kept them, the artifact).
    pub inputs: Vec<(u64, String)>,
}

struct Run {
    created: std::time::Instant,
    run: String,
    status: String,
    conclusion: Option<String>,
    log: Vec<String>,
    zip: Option<Vec<u8>>,
    results: Option<Vec<u8>>,
    /// Files the run kept (--keep), as the artifact xt-keep-<run>.
    kept: Option<PathBuf>,
    pgid: Option<i32>,
    polls: u32,
}

#[derive(Default)]
struct Inner {
    runs: BTreeMap<u64, Run>,
    next: u64,
    seen: Seen,
    times_visible: bool,
}

pub struct FakeGithub {
    pub url: String,
    pub runs_repo: PathBuf,
    inner: Arc<Mutex<Inner>>,
    _work: tempfile::TempDir,
}

const STEP: &str = include_str!("../../src/kind/github-step.sh");

impl FakeGithub {
    /// mode: "ids" answers a dispatch with the run's id, as github.com does now;
    /// "no-ids" answers 204; "lose-answer" starts the run, then answers 502;
    /// "slow-list" answers 204 and lists the run only two seconds after.
    pub fn start(runs_repo: &Path, mode: &'static str) -> FakeGithub {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // As on github.com, logs and artifacts are served from another origin.
        let blobs = TcpListener::bind("127.0.0.1:0").unwrap();
        let blob_url = format!("http://{}", blobs.local_addr().unwrap());
        let inner = Arc::new(Mutex::new(Inner { next: 1000, ..Default::default() }));
        let work = tempfile::tempdir().unwrap();
        let state = Arc::clone(&inner);
        let repo = runs_repo.to_path_buf();
        let work_dir = work.path().to_path_buf();
        let (base, blob_base) = (url.clone(), blob_url.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                handle(stream, &state, &base, &blob_base, &repo, &work_dir, mode);
            }
        });
        let state = Arc::clone(&inner);
        let (base, blob_base) = (url.clone(), blob_url.clone());
        let (repo, work_dir) = (runs_repo.to_path_buf(), work.path().to_path_buf());
        std::thread::spawn(move || {
            for stream in blobs.incoming().flatten() {
                handle(stream, &state, &base, &blob_base, &repo, &work_dir, mode);
            }
        });
        FakeGithub { url, runs_repo: runs_repo.to_path_buf(), inner, _work: work }
    }

    pub fn publish_times(&self) {
        self.inner.lock().unwrap().times_visible = true;
    }

    pub fn finish_pending(&self) {
        let mut inner = self.inner.lock().unwrap();
        let run = inner.runs.values_mut().next().unwrap();
        run.status = "completed".into();
        run.conclusion = Some("success".into());
    }

    pub fn seen<T>(&self, f: impl FnOnce(&Seen) -> T) -> T {
        f(&self.inner.lock().unwrap().seen)
    }
}

pub struct Request {
    pub method: String,
    pub path: String,
    pub auth: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut auth = None;
    let mut headers = Vec::new();
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        headers.push((k.to_ascii_lowercase(), v.trim().to_string()));
        match k.to_ascii_lowercase().as_str() {
            "authorization" => auth = Some(v.trim().to_string()),
            "content-length" => length = v.trim().parse().ok()?,
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request { method, path, auth, headers, body })
}

pub fn respond(stream: &mut TcpStream, status: u16, headers: &[(&str, String)], body: &[u8]) {
    let mut head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

pub fn json_reply(stream: &mut TcpStream, status: u16, v: Value) {
    respond(stream, status, &[("Content-Type", "application/json".into())], v.to_string().as_bytes());
}

fn valid_jwt(auth: &str) -> bool {
    use super::fake_oracle::b64;
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
    let Some((text, signature)) = auth.strip_prefix("Bearer ").and_then(|t| t.rsplit_once('.')) else { return false };
    let Some((header, body)) = text.split_once('.') else { return false };
    let decode = |s: &str| b64(&s.replace('-', "+").replace('_', "/"));
    let key = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, b64(include_str!("../data/oci-test-key.pub.b64")));
    if key.verify(text.as_bytes(), &decode(signature)).is_err() {
        return false;
    }
    let Ok(header) = serde_json::from_slice::<Value>(&decode(header)) else { return false };
    let Ok(claims) = serde_json::from_slice::<Value>(&decode(body)) else { return false };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    header["alg"] == "RS256"
        && claims["iss"] == "Iv1.fixture"
        && claims["iat"].as_u64().is_some_and(|n| (now - 100..=now - 60).contains(&n))
        && claims["exp"].as_u64().is_some_and(|n| (now + 500..=now + 540).contains(&n))
}

fn token_expiry(delta: i64) -> String {
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as libc::time_t + delta;
    let mut tm = std::mem::MaybeUninit::uninit();
    // SAFETY: valid output storage for the converted UTC timestamp.
    let t = unsafe {
        assert!(!libc::gmtime_r(&now, tm.as_mut_ptr()).is_null());
        tm.assume_init()
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec
    )
}

fn handle(
    mut stream: TcpStream,
    inner: &Arc<Mutex<Inner>>,
    base: &str,
    blob: &str,
    repo: &Path,
    work: &Path,
    mode: &str,
) {
    let Some(req) = read_request(&mut stream) else { return };
    let path = req.path.split('?').next().unwrap_or_default().to_string();
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if parts.first() == Some(&"blob") {
        let mut g = inner.lock().unwrap();
        if req.auth.is_some() {
            g.seen.blob_with_auth += 1;
        }
        let id: u64 = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
        match (parts.get(1), g.runs.get(&id)) {
            (Some(&"log"), Some(r)) => {
                let text: String = r.log.iter().map(|l| format!("2026-12-01T18:00:00.0000000Z {l}\n")).collect();
                respond(&mut stream, 200, &[], format!("\u{feff}{text}").as_bytes())
            }
            (Some(&"results"), Some(Run { results: Some(z), .. })) => respond(&mut stream, 200, &[], z),
            (Some(&"zip"), Some(Run { zip: Some(z), .. })) => respond(&mut stream, 200, &[], z),
            _ => respond(&mut stream, 404, &[], b""),
        }
        return;
    }
    if mode.starts_with("app") {
        let jwt = matches!(path.as_str(), "/app" | "/repos/o/r/installation" | "/app/installations/42/access_tokens");
        if jwt && !req.auth.as_deref().is_some_and(valid_jwt) {
            return json_reply(&mut stream, 401, json!({"message":"invalid JWT"}));
        }
        match (req.method.as_str(), path.as_str()) {
            ("GET", "/app") => {
                return json_reply(&mut stream, 200, json!({"slug":"crosstown-test","client_id":"Iv1.fixture"}));
            }
            ("GET", "/repos/o/r/installation") => {
                inner.lock().unwrap().seen.app_checks += 1;
                return json_reply(
                    &mut stream,
                    200,
                    json!({"id":42,"account":{"login":if mode=="app-owner" { "elsewhere" } else { "o" }},
                        "target_type":"Organization","suspended_at":if mode=="app-suspended" { json!("2026-01-01T00:00:00Z") } else { Value::Null }}),
                );
            }
            ("POST", "/app/installations/42/access_tokens") => {
                let data: Value = serde_json::from_slice(&req.body).unwrap();
                inner.lock().unwrap().seen.token_requests.push(data);
                let mut reply = json!({"token":"fixture-app-token","permissions":{"actions":"write","contents":"write","metadata":"read"},
                    "expires_at":token_expiry(3600),"repositories":[{"full_name":"o/r","private":true}]});
                match mode {
                    "app-refused" => {
                        return json_reply(&mut stream, 403, json!({"message":"sensitive-error fixture-app-token"}));
                    }
                    "app-public" => reply["repositories"][0]["private"] = false.into(),
                    "app-other" => reply["repositories"][0]["full_name"] = "o/other".into(),
                    "app-broad" => reply["repositories"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"full_name":"o/other","private":true})),
                    "app-permissions" => reply["permissions"]["administration"] = "write".into(),
                    "app-malformed" => reply = json!([]),
                    "app-missing" => reply["permissions"] = Value::Null,
                    "app-expired" => reply["expires_at"] = token_expiry(-1).into(),
                    _ => (),
                }
                return json_reply(&mut stream, 201, reply);
            }
            _ => (),
        }
        if req.auth.as_deref() != Some("Bearer fixture-app-token") {
            return json_reply(&mut stream, 401, json!({"message":"not an installation token"}));
        }
        match (req.method.as_str(), path.as_str()) {
            ("GET", "/repos/o/r") => {
                if mode == "app-denied" {
                    return json_reply(&mut stream, 403, json!({"message":"sensitive-error fixture-app-token"}));
                }
                return json_reply(&mut stream, 200, json!({"full_name":"o/r","private":mode!="app-public-after"}));
            }
            ("GET", "/repos/o/r/actions/workflows/xt.yml") => {
                if mode == "app-invisible" {
                    return json_reply(&mut stream, 404, json!({"message":"sensitive-error fixture-app-token"}));
                }
                if mode == "app-path" {
                    return json_reply(
                        &mut stream,
                        200,
                        json!({"state":"active","path":".github/workflows/other.yml"}),
                    );
                }
                return json_reply(
                    &mut stream,
                    200,
                    json!({"state":if mode=="app-disabled" { "disabled_manually" } else { "active" },"path":".github/workflows/xt.yml"}),
                );
            }
            ("GET", "/repos/o/r/contents/.github/workflows/xt.yml") => {
                if mode == "app-unreadable" {
                    return json_reply(&mut stream, 403, json!({"message":"sensitive-error fixture-app-token"}));
                }
                let content = if mode == "app-changed" {
                    "different".into()
                } else {
                    std::fs::read_to_string(repo.parent().unwrap().join("fixture.yml")).unwrap()
                };
                return json_reply(
                    &mut stream,
                    200,
                    json!({"content":super::fake_oracle::b64_encode(content.as_bytes())}),
                );
            }
            _ => (),
        }
    } else if req.auth.as_deref() != Some(&format!("Bearer {TOKEN}")) {
        return json_reply(&mut stream, 401, json!({"message": "Bad credentials"}));
    }
    if matches!(parts.first(), Some(&"users" | &"organizations")) && parts.get(2) == Some(&"settings") {
        let requests = {
            let mut g = inner.lock().unwrap();
            g.seen.bills.push(req.path.clone());
            g.seen.bills.len()
        };
        if mode == "bill-failure" && requests > 1 {
            return json_reply(&mut stream, 403, json!({"message":"private-error"}));
        }
        if mode == "bill-malformed" {
            return json_reply(&mut stream, 200, json!({"usageItems":[{"product":"actions","quantity":-10}]}));
        }
        if mode.starts_with("bill-") {
            let sandbox = if mode == "bill-rises" && requests > 1 { 0.036 } else { 0.006 };
            return json_reply(
                &mut stream,
                200,
                json!({"usageItems":[
                 {"product":"Actions","unitType":"minutes","sku":"actions_linux","quantity":2,"grossAmount":0.012,"netAmount":0,"repositoryName":"o/r"},
                 {"product":"Actions","unitType":"minutes","sku":"actions_windows","quantity":4,"grossAmount":0.048,"netAmount":0,"repositoryName":"o/elsewhere"},
                 {"product":"Actions","unitType":"minutes","sku":"actions_linux","quantity":100,"grossAmount":0.60,"netAmount":0,"repositoryName":"o/open-lib"},
                 {"product":"actions","unitType":"GigabyteHours","sku":"actions_storage","quantity":10,"grossAmount":1.0,"netAmount":0},
                 {"product":"sandbox","unitType":"hours","sku":"sandbox_memory","grossAmount":sandbox,"netAmount":0},
                 {"product":"sandbox","unitType":"hours","sku":"sandbox_snapshot","grossAmount":5,"netAmount":0}
                ]}),
            );
        }
        let items = json!([
            {"product": "actions", "sku": "Actions Linux", "unitType": "Minutes", "quantity": 30.0, "grossAmount": 0.18, "netAmount": 0.0, "repositoryName": "open-lib"},
            {"product": "actions", "sku": "Actions Linux", "unitType": "Minutes", "quantity": 5.0, "grossAmount": 0.03, "netAmount": 0.0, "repositoryName": "r"},
            {"product": "actions", "sku": "Actions storage", "unitType": "GigabyteHours", "quantity": 9.0, "grossAmount": 0.01, "netAmount": 0.0},
            {"product": "actions", "sku": "Actions macOS 3-core", "unitType": "Minutes", "quantity": 2.0, "grossAmount": 0.12, "netAmount": 0.12, "repositoryName": "r"},
        ]);
        return json_reply(&mut stream, 200, json!({"usageItems": items}));
    }
    // /repos/o/r/...
    let rest: Vec<&str> = parts.iter().skip(3).copied().collect();
    let num = |i: usize| rest.get(i).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    match (req.method.as_str(), rest.as_slice()) {
        ("GET", []) => {
            if mode == "stall-body" || mode == "stall-headers" {
                if mode == "stall-body" {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n{");
                }
                stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
                let _ = stream.read(&mut [0]);
                return;
            }
            let private = !matches!(parts.get(2), Some(&"open-lib" | &"public"));
            json_reply(&mut stream, 200, json!({"private": private}))
        }
        ("GET", ["actions", "workflows", _]) => json_reply(&mut stream, 200, json!({"id": 1})),
        ("POST", ["actions", "workflows", _, "dispatches"]) => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let id = {
                let mut g = inner.lock().unwrap();
                g.next += 1;
                let id = g.next;
                g.seen.dispatches.push(body.clone());
                let run = body["inputs"]["run"].as_str().unwrap_or_default().to_string();
                g.runs.insert(
                    id,
                    Run {
                        created: std::time::Instant::now(),
                        run,
                        status: "queued".into(),
                        conclusion: None,
                        log: vec![],
                        zip: None,
                        results: None,
                        kept: None,
                        pgid: None,
                        polls: 0,
                    },
                );
                id
            };
            if matches!(mode, "reject-cancel" | "app-reject-cancel") {
                inner.lock().unwrap().runs.get_mut(&id).unwrap().status = "in_progress".into();
                return json_reply(&mut stream, 200, json!({"workflow_run_id": id}));
            }
            let spec: Value = serde_json::from_str(body["inputs"]["spec"].as_str().unwrap_or("{}")).unwrap_or_default();
            let (state, repo, dir) = (Arc::clone(inner), repo.to_path_buf(), work.join(id.to_string()));
            std::thread::spawn(move || runner(&state, id, &spec, &repo, &dir));
            match mode {
                "ids" => json_reply(&mut stream, 200, json!({"workflow_run_id": id, "run_url": "x", "html_url": "x"})),
                "lose-answer" | "app-lost" => json_reply(&mut stream, 502, json!({"message": "Bad Gateway"})),
                _ => respond(&mut stream, 204, &[], b""),
            }
        }
        ("GET", ["actions", "workflows", _, "runs"]) => {
            let g = inner.lock().unwrap();
            let late = mode == "slow-list";
            let runs: Vec<Value> = g
                .runs
                .iter()
                .filter(|(_, r)| !late || r.created.elapsed() > std::time::Duration::from_secs(2))
                .map(|(id, r)| json!({"id": id, "display_title": format!("xt {}", r.run)}))
                .collect();
            json_reply(&mut stream, 200, json!({"workflow_runs": runs}))
        }
        ("GET", ["actions", "runs", _, "jobs"]) => {
            let mut g = inner.lock().unwrap();
            let id = num(2);
            let hide_time = mode == "missing-time" && !g.times_visible;
            let Some(r) = g.runs.get_mut(&id) else {
                return json_reply(&mut stream, 404, json!({"message": "Not Found"}));
            };
            r.polls += 1;
            // As github.com does, a run just dispatched isn't there for a moment.
            if r.polls == 1 {
                return json_reply(&mut stream, 404, json!({"message": "Not Found"}));
            }

            let shown = if r.status == "in_progress" && r.polls < 3 { "queued" } else { r.status.as_str() };
            let later = if shown == "completed" {
                json!({"status": "completed", "conclusion": "skipped"})
            } else {
                json!({"status": "pending", "conclusion": null})
            };
            let steps = if shown == "queued" {
                json!([])
            } else {
                json!([
                    {"number": 1, "name": "Check out", "status": "completed", "conclusion": "success"},
                    {"number": 2, "name": "Restore the cache", "status": "completed", "conclusion": "skipped"},
                    {"number": 3, "name": "Run", "status": shown, "conclusion": r.conclusion},
                    {"number": 4, "name": "Upload fetched files", "status": later["status"], "conclusion": later["conclusion"]},
                ])
            };
            let mut job = json!({
                "id": id, "status": shown, "conclusion": r.conclusion, "runner_name": "fake-runner",
                "started_at": "2026-12-01T18:00:00Z", "completed_at": if mode=="full-limit" {"2026-12-01T18:11:30Z"}else{"2026-12-01T18:01:30Z"}, "steps": steps,
            });
            if hide_time {
                job["completed_at"] = Value::Null;
            }
            json_reply(&mut stream, 200, json!({"total_count": 1, "jobs": [job]}))
        }
        ("GET", ["actions", "runs", _]) => {
            let g = inner.lock().unwrap();
            match g.runs.get(&num(2)) {
                Some(r) => json_reply(
                    &mut stream,
                    200,
                    json!({"id": num(2), "display_title":format!("xt {}",r.run), "status": r.status, "conclusion": r.conclusion}),
                ),
                None => json_reply(&mut stream, 404, json!({"message": "Not Found"})),
            }
        }
        ("POST", ["actions", "runs", _, "cancel"]) => {
            let mut g = inner.lock().unwrap();
            let id = num(2);
            g.seen.cancels.push(id);
            if matches!(mode, "reject-cancel" | "app-reject-cancel") {
                return json_reply(&mut stream, 403, json!({"message":"cancellation refused"}));
            }
            if let Some(pg) = g.runs.get(&id).and_then(|r| r.pgid) {
                let _ = Command::new("kill").arg("-TERM").arg("--").arg(format!("-{pg}")).status();
            }
            json_reply(&mut stream, 202, json!({}))
        }
        ("GET", ["actions", "jobs", _, "logs"]) => {
            let g = inner.lock().unwrap();
            match g.runs.get(&num(2)) {
                Some(r) if r.status == "completed" => {
                    respond(&mut stream, 302, &[("Location", format!("{blob}/blob/log/{}", num(2)))], b"")
                }
                _ => json_reply(&mut stream, 404, json!({"message": "Not Found"})),
            }
        }
        ("GET", ["actions", "runs", _, "artifacts"]) => {
            let g = inner.lock().unwrap();
            let mut arts: Vec<Value> = g
                .runs
                .get(&num(2))
                .filter(|r| r.zip.is_some())
                .map(|r| {
                    vec![json!({"name": format!("xt-{}", r.run), "archive_download_url": format!("{base}/repos/o/r/actions/artifacts/{}/zip", num(2))})]
                })
                .unwrap_or_default();
            if let Some(r) = g.runs.get(&num(2)).filter(|r| r.results.is_some()) {
                arts.push(json!({"name": format!("xt-results-{}", r.run),"archive_download_url": format!("{blob}/blob/results/{}",num(2))}));
            }
            if let Some(r) = g.runs.get(&num(2)).filter(|r| r.kept.is_some()) {
                arts.push(json!({"name": format!("xt-keep-{}", r.run)}));
            }
            json_reply(&mut stream, 200, json!({"artifacts": arts}))
        }
        ("GET", ["actions", "artifacts", _, "zip"]) => {
            respond(&mut stream, 302, &[("Location", format!("{blob}/blob/zip/{}", num(2)))], b"")
        }
        _ => json_reply(&mut stream, 404, json!({"message": format!("no route {} {}", req.method, path)})),
    }
}

/// What a runner does with the workflow: check out the branch, run the step.
fn runner(state: &Arc<Mutex<Inner>>, id: u64, spec: &Value, repo: &Path, dir: &Path) {
    std::fs::create_dir_all(dir.join("tmp")).unwrap();
    let branch = spec["branch"].as_str().unwrap_or_default();
    let pinned = branch.len() == 40 && branch.bytes().all(|b| b.is_ascii_hexdigit());
    let mut cmd = Command::new("git");
    cmd.args(["clone", "-q"]);
    if pinned {
        cmd.arg("--no-checkout");
    } else {
        cmd.args(["--branch", branch]);
    }
    let ok = cmd.arg(repo).arg(dir.join("src")).status().is_ok_and(|s| s.success())
        && (!pinned
            || Command::new("git")
                .current_dir(dir.join("src"))
                .args(["checkout", "-q", "--detach", branch])
                .status()
                .is_ok_and(|s| s.success()));
    if !ok {
        let mut g = state.lock().unwrap();
        let r = g.runs.get_mut(&id).unwrap();
        r.status = "completed".into();
        r.conclusion = Some("failure".into());
        r.log = vec!["checkout failed".into()];
        return;
    }
    let run = state.lock().unwrap().runs[&id].run.clone();
    let field = |k: &str| spec[k].as_str().unwrap_or_default().to_string();
    let output = dir.join("output");
    std::fs::write(&output, "").unwrap();
    // As the workflow's "Get the input" step, with the job's own token.
    if let Ok(from) = field("input_run_id").parse::<u64>() {
        let mut g = state.lock().unwrap();
        let kept = g
            .runs
            .get(&from)
            .and_then(|r| (format!("xt-keep-{}", r.run) == field("input_name")).then(|| r.kept.clone()).flatten());
        if let Some(kept) = kept {
            let into = dir.join("tmp/xt-in");
            std::fs::create_dir_all(&into).unwrap();
            assert!(Command::new("cp").arg("-R").arg(kept.join(".")).arg(&into).status().unwrap().success());
            g.seen.inputs.push((from, field("input_name")));
        }
    }
    // A cache (sticky disk or restored) outlives the run: one directory for every run here.
    if field("cache") != "none" && !field("cache").is_empty() {
        let kept = repo.with_extension("cache");
        std::fs::create_dir_all(&kept).unwrap();
        std::os::unix::fs::symlink(&kept, dir.join("xt-cache")).unwrap();
    }
    let mut child = Command::new("bash")
        .arg("-c")
        .arg(format!("exec 2>&1\n{STEP}").replace(
            "{{COLLECT}}",
            &format!("'{}'", include_str!("../../src/kind/collect.py").replace('\'', "'\"'\"'")),
        ))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", std::env::var("HOME").unwrap_or_default())
        .env("XT_RUN_ID", &run)
        .env("XT_SPEC_COMMAND", field("command"))
        .env("XT_SPEC_DIR", field("dir"))
        .env("XT_SPEC_SETUP", field("setup"))
        .env("XT_SPEC_ENV", field("env"))
        .env("XT_SPEC_RESULTS", field("results"))
        .env("XT_SPEC_FETCH", field("fetch"))
        .env("XT_SPEC_KEEP", field("keep"))
        .env("XT_SPEC_CACHE", field("cache"))
        .env("XT_SPEC_NONCE", field("nonce"))
        .env("GITHUB_WORKSPACE", dir)
        .env("RUNNER_TEMP", dir.join("tmp"))
        .env("GITHUB_OUTPUT", &output)
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    {
        let mut g = state.lock().unwrap();
        let r = g.runs.get_mut(&id).unwrap();
        r.pgid = Some(child.id() as i32);
        r.status = "in_progress".into();
    }
    let mut text = String::new();
    child.stdout.take().unwrap().read_to_string(&mut text).unwrap();
    let status = child.wait().unwrap();
    let outputs = std::fs::read_to_string(&output).unwrap_or_default();
    let fetched = outputs.contains("fetched=yes");
    let kept = outputs.contains("kept=yes").then(|| dir.join("tmp/xt-keep"));
    let results = outputs.contains("results=yes").then(|| zip_dir(&dir.join("tmp/xt-results")));
    let zip = fetched.then(|| zip_dir(&dir.join("tmp/xt-out")));
    let mut g = state.lock().unwrap();
    let cancelled = g.seen.cancels.contains(&id);
    let r = g.runs.get_mut(&id).unwrap();
    r.log = text.lines().map(String::from).collect();
    r.zip = zip;
    r.results = results;
    r.kept = kept;
    r.status = "completed".into();
    r.conclusion = Some(
        if cancelled {
            "cancelled"
        } else if status.success() {
            "success"
        } else {
            "failure"
        }
        .into(),
    );
}

pub fn zip_dir(root: &Path) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let name = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                    w.start_file(name, opts).unwrap();
                    w.write_all(&std::fs::read(&p).unwrap()).unwrap();
                }
            }
        }
        w.finish().unwrap();
    }
    buf.into_inner()
}
