//! A fake CircleCI: the API v2 calls xt makes, and a machine that runs the
//! real job script against a local bare repository standing in for the runs
//! repository.

use std::{
    collections::BTreeMap,
    io::Read,
    net::{TcpListener, TcpStream},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};

use super::fake_github::{json_reply, read_request, respond};

pub const TOKEN: &str = "circle-token";

#[derive(Default)]
pub struct Seen {
    pub triggers: Vec<Value>,
    pub cancels: Vec<String>,
    /// Requests to the storage host, and how many carried the token.
    pub storage_hits: u32,
    pub storage_with_token: u32,
    /// Requests to the artifact host, and how many carried the token.
    pub artifact_hits: u32,
    pub artifact_with_token: u32,
}

struct Pipeline {
    created: std::time::Instant,
    workflow: String,
    job: u64,
    status: String,
    artifacts: BTreeMap<String, Vec<u8>>,
    pgid: Option<i32>,
    polls: u32,
}

#[derive(Default)]
struct Inner {
    pipelines: BTreeMap<String, Pipeline>,
    next: u64,
    seen: Seen,
    lost: Option<(String, String)>,
    /// "ok"; "errored" (every trigger errors); "storage" (artifacts redirect to,
    /// or sit on, another host); "artifact-host" (artifacts sit on their own host,
    /// which wants the token); "evil-paths"; "paged" (one artifact a page);
    /// "slow-workflow" (a pipeline's workflow shows up two seconds late).
    mode: &'static str,
}

pub struct FakeCircleci {
    pub url: String,
    /// The origin standing in for output.circle-artifacts.com.
    pub artifacts_url: String,
    inner: Arc<Mutex<Inner>>,
    _work: tempfile::TempDir,
}

const STEP: &str = include_str!("../../src/kind/circleci-step.sh");

impl FakeCircleci {
    pub fn start(runs_repo: &Path, mode: &'static str) -> FakeCircleci {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // Another origin, standing in for the storage CircleCI's artifacts end up on.
        let storage = TcpListener::bind("127.0.0.1:0").unwrap();
        let storage_url = format!("http://{}", storage.local_addr().unwrap());
        // Another origin again, standing in for output.circle-artifacts.com.
        let artifacts = TcpListener::bind("127.0.0.1:0").unwrap();
        let artifacts_url = format!("http://{}", artifacts.local_addr().unwrap());
        let inner = Arc::new(Mutex::new(Inner { next: 500, mode, ..Default::default() }));
        let work = tempfile::tempdir().unwrap();
        let hosts = Hosts { base: url.clone(), store: storage_url.clone(), artifacts: artifacts_url.clone() };
        let (state, repo, dir) = (Arc::clone(&inner), runs_repo.to_path_buf(), work.path().to_path_buf());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                handle(stream, &state, &hosts, &repo, &dir);
            }
        });
        let (state, store) = (Arc::clone(&inner), storage_url.clone());
        std::thread::spawn(move || {
            for mut stream in artifacts.incoming().flatten() {
                let Some(req) = read_request(&mut stream) else { continue };
                let mut g = state.lock().unwrap();
                g.seen.artifact_hits += 1;
                // As output.circle-artifacts.com since 19 December 2026: 404 without the token.
                if !req.headers.iter().any(|(k, v)| k == "circle-token" && v == TOKEN) {
                    respond(&mut stream, 404, &[], b"");
                    continue;
                }
                g.seen.artifact_with_token += 1;
                // /output/job/<n>/artifacts/0/<path>
                let parts: Vec<&str> = req.path.trim_start_matches('/').split('/').collect();
                let n: u64 = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                let path = parts.get(5..).map(|p| p.join("/")).unwrap_or_default();
                if path.starts_with("xt/files/") {
                    // Files go on to storage, which must never see the token.
                    let authority = store.strip_prefix("http:").unwrap();
                    respond(&mut stream, 302, &[("Location", format!("{authority}/store/{n}/{path}"))], b"");
                    continue;
                }
                match g.pipelines.values().find(|p| p.job == n).and_then(|p| p.artifacts.get(&path)) {
                    Some(bytes) => respond(&mut stream, 200, &[], bytes),
                    None => respond(&mut stream, 404, &[], b""),
                }
            }
        });
        let state = Arc::clone(&inner);
        std::thread::spawn(move || {
            for mut stream in storage.incoming().flatten() {
                let Some(req) = read_request(&mut stream) else { continue };
                let mut g = state.lock().unwrap();
                g.seen.storage_hits += 1;
                if req.headers.iter().any(|(k, _)| k == "circle-token") {
                    g.seen.storage_with_token += 1;
                }
                let parts: Vec<&str> = req.path.trim_start_matches('/').split('/').collect();
                let n: u64 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
                let path = parts.get(2..).map(|p| p.join("/")).unwrap_or_default();
                match g.pipelines.values().find(|p| p.job == n).and_then(|p| p.artifacts.get(&path)) {
                    Some(bytes) => respond(&mut stream, 200, &[], bytes),
                    None => respond(&mut stream, 404, &[], b""),
                }
            }
        });
        FakeCircleci { url, artifacts_url, inner, _work: work }
    }

    pub fn reveal_snapshot(&self) {
        self.inner.lock().unwrap().mode = "recovered";
    }

    pub fn seen<T>(&self, f: impl FnOnce(&Seen) -> T) -> T {
        f(&self.inner.lock().unwrap().seen)
    }
}

/// The fake's origins: its API, the storage artifacts end up on, and the artifact host.
struct Hosts {
    base: String,
    store: String,
    artifacts: String,
}

fn handle(mut stream: TcpStream, inner: &Arc<Mutex<Inner>>, hosts: &Hosts, repo: &Path, work: &Path) {
    let (base, store) = (hosts.base.as_str(), hosts.store.as_str());
    let Some(req) = read_request(&mut stream) else { return };
    let path = req.path.split('?').next().unwrap_or_default().to_string();
    // Stands in for GitHub too, for xt's check that the runs repository is private.
    if let Some(repo) = path.strip_prefix("/repos/") {
        let private = repo != "o/public";
        return json_reply(&mut stream, 200, json!({"full_name": repo, "private": private}));
    }
    let token = req.headers.iter().find(|(k, _)| k == "circle-token").map(|(_, v)| v.as_str());
    if token != Some(TOKEN) {
        return json_reply(&mut stream, 401, json!({"message": "Invalid token provided."}));
    }
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (req.method.as_str(), parts.as_slice()) {
        ("GET", ["me"]) => json_reply(&mut stream, 200, json!({"login": "tester"})),
        ("POST", ["project", .., "pipeline", "run"]) => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            // As CircleCI: a parameter's value is at most 512 characters.
            if let Some((k, _)) = body["parameters"]
                .as_object()
                .and_then(|p| p.iter().find(|(_, v)| v.as_str().is_some_and(|s| s.len() > 512)))
            {
                let message = format!("Value of '{k}' exceeds the maximum size of 512.");
                return json_reply(&mut stream, 400, json!({"message": message}));
            }
            if body["config"]["branch"] != body["checkout"]["branch"] {
                let message = "Config ref must match checkout ref when both are from the same repository.";
                return json_reply(&mut stream, 400, json!({"message": message}));
            }
            let mut g = inner.lock().unwrap();
            g.next += 1;
            let n = g.next;
            let id = format!("pipe-{n}");
            g.seen.triggers.push(body.clone());
            let errored = g.mode == "errored";
            let status = if errored { "errored" } else { "not_running" };
            g.pipelines.insert(
                id.clone(),
                Pipeline {
                    created: std::time::Instant::now(),
                    workflow: format!("wf-{n}"),
                    job: n,
                    status: status.into(),
                    artifacts: BTreeMap::new(),
                    pgid: None,
                    polls: 0,
                },
            );
            if g.mode == "lost" {
                let branch = body["checkout"]["branch"].as_str().unwrap();
                let revision = super::git(repo, &["rev-parse", &format!("refs/heads/{branch}")]);
                g.lost = Some((branch.to_string(), revision));
                g.pipelines.get_mut(&id).unwrap().status = "success".into();
                return json_reply(&mut stream, 502, json!({"message": "lost reply"}));
            }
            if !errored {
                let (state, repo, dir, id2) = (Arc::clone(inner), repo.to_path_buf(), work.join(&id), id.clone());
                std::thread::spawn(move || machine(&state, &id2, &body, &repo, &dir));
            }
            json_reply(&mut stream, 201, json!({"id": id, "number": n, "state": "created"}))
        }
        ("GET", ["project", .., "pipeline"]) => {
            let g = inner.lock().unwrap();
            let (branch, revision) = g.lost.as_ref().unwrap();
            let revision = if g.mode == "recovered" { revision.as_str() } else { "different" };
            let id = g.pipelines.keys().next().unwrap();
            json_reply(&mut stream, 200, json!({"items": [{"id":id, "vcs": {"branch":branch, "revision":revision}}]}))
        }
        ("GET", ["pipeline", id]) => {
            let g = inner.lock().unwrap();
            match g.pipelines.get(*id) {
                Some(p) if p.status == "errored" => json_reply(
                    &mut stream,
                    200,
                    json!({"id": id, "state": "errored", "errors": [{"type": "config", "message": "Unknown parameter"}]}),
                ),
                Some(_) => json_reply(&mut stream, 200, json!({"id": id, "state": "created"})),
                None => json_reply(&mut stream, 404, json!({"message": "Not found"})),
            }
        }
        ("GET", ["pipeline", id, "workflow"]) => {
            let mut g = inner.lock().unwrap();
            let slow = g.mode == "slow-workflow";
            let Some(p) = g.pipelines.get_mut(*id) else { return json_reply(&mut stream, 404, json!({})) };
            p.polls += 1;
            // A pipeline has no workflow for a moment after it's made (two seconds when slow).
            let early = p.polls < 2 || (slow && p.created.elapsed() < std::time::Duration::from_secs(2));
            let items = if early || p.status == "errored" { json!([]) } else { json!([{"id": p.workflow}]) };
            json_reply(&mut stream, 200, json!({"items": items}))
        }
        ("GET", ["workflow", wf, "job"]) => {
            let g = inner.lock().unwrap();
            let p = g.pipelines.values().find(|p| p.workflow == *wf);
            let items = match p {
                Some(p) => json!([{
                    "job_number": p.job, "status": p.status,
                    "started_at": "2026-12-01T18:00:00Z", "stopped_at": "2026-12-01T18:02:10Z",
                }]),
                None => json!([]),
            };
            json_reply(&mut stream, 200, json!({"items": items}))
        }
        ("GET", ["workflow", wf]) => {
            let g = inner.lock().unwrap();
            match g.pipelines.values().find(|p| p.workflow == *wf) {
                Some(p) => json_reply(&mut stream, 200, json!({"id": wf, "status": p.status})),
                None => json_reply(&mut stream, 404, json!({"message": "Not found"})),
            }
        }
        ("POST", ["workflow", wf, "cancel"]) => {
            let mut g = inner.lock().unwrap();
            g.seen.cancels.push(wf.to_string());
            if let Some(pg) = g.pipelines.values().find(|p| p.workflow == *wf).and_then(|p| p.pgid) {
                let _ = Command::new("kill").arg("-TERM").arg("--").arg(format!("-{pg}")).status();
            }
            json_reply(&mut stream, 202, json!({"message": "Accepted."}))
        }
        ("GET", ["project", .., job, "artifacts"]) => {
            let g = inner.lock().unwrap();
            let n: u64 = job.parse().unwrap_or(0);
            let mut items: Vec<Value> = g
                .pipelines
                .values()
                .filter(|p| p.job == n)
                .flat_map(|p| p.artifacts.keys())
                .map(|path| {
                    // "storage": results sit on the storage host itself, the rest redirect there.
                    let url = if g.mode == "storage" && path.starts_with("xt/files/") {
                        format!("{store}/store/{n}/{path}")
                    } else if g.mode == "artifact-host" {
                        format!("{}/output/job/{n}/artifacts/0/{path}", hosts.artifacts)
                    } else {
                        format!("{base}/blob/{n}/{path}")
                    };
                    json!({"path": path, "url": url, "node_index": 0})
                })
                .collect();
            if g.mode == "evil-paths" {
                items
                    .push(json!({"path": "xt/files/../../escape.txt", "url": format!("{base}/blob/{n}/xt/exit-code")}));
            }
            if g.mode == "paged" {
                // One artifact a page; the page token is the item's index.
                let at: usize =
                    req.path.split("page-token=").nth(1).and_then(|t| t.split('&').next()?.parse().ok()).unwrap_or(0);
                let next = (at + 1 < items.len()).then(|| (at + 1).to_string());
                let page: Vec<Value> = items.into_iter().skip(at).take(1).collect();
                return json_reply(&mut stream, 200, json!({"items": page, "next_page_token": next}));
            }
            json_reply(&mut stream, 200, json!({"items": items, "next_page_token": null}))
        }
        ("GET", ["blob", job, rest @ ..]) => {
            let g = inner.lock().unwrap();
            let n: u64 = job.parse().unwrap_or(0);
            let path = rest.join("/");
            if g.mode == "storage" {
                // As output.circle-artifacts.com does: a redirect to the storage host.
                let authority = store.strip_prefix("http:").unwrap();
                return respond(&mut stream, 302, &[("Location", format!("{authority}/store/{n}/{path}"))], b"");
            }
            match g.pipelines.values().find(|p| p.job == n).and_then(|p| p.artifacts.get(&path)) {
                Some(bytes) => respond(&mut stream, 200, &[], bytes),
                None => respond(&mut stream, 404, &[], b""),
            }
        }
        _ => json_reply(&mut stream, 404, json!({"message": format!("no route {} {path}", req.method)})),
    }
}

/// What the machine does with the config: check out the branch, run the step,
/// store ~/xt-art as artifacts under xt/.
fn machine(state: &Arc<Mutex<Inner>>, id: &str, body: &Value, repo: &Path, home: &Path) {
    std::fs::create_dir_all(home).unwrap();
    let branch = body["checkout"]["branch"].as_str().unwrap_or_default();
    let ok = Command::new("git")
        .args(["clone", "-q", "--branch", branch])
        .arg(repo)
        .arg(home.join("src"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    // As CircleCI: the config comes from the checked-out ref.
    if !ok || !home.join("src/.circleci/xt.yml").exists() {
        state.lock().unwrap().pipelines.get_mut(id).unwrap().status = "failed".into();
        return;
    }
    if body["parameters"]["cache"] == true {
        let kept = repo.with_extension("cache");
        std::fs::create_dir_all(&kept).unwrap();
        std::os::unix::fs::symlink(&kept, home.join("xt-cache")).unwrap();
    }
    let mut child = Command::new("bash")
        .arg("-c")
        .arg(format!("exec 2>&1\n{STEP}").replace(
            "{{COLLECT}}",
            &format!("'{}'", include_str!("../../src/kind/collect.py").replace('\'', "'\"'\"'")),
        ))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .envs(
            body["parameters"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| k.starts_with("spec_"))
                .map(|(k, v)| (format!("XT_SPEC_{}", &k[5..]), v.as_str().unwrap_or_default().to_string())),
        )
        .current_dir(home.join("src"))
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    {
        let mut g = state.lock().unwrap();
        let p = g.pipelines.get_mut(id).unwrap();
        p.pgid = Some(child.id() as i32);
        p.status = "running".into();
    }
    let mut console = String::new();
    child.stdout.take().unwrap().read_to_string(&mut console).unwrap();
    child.wait().unwrap();
    let mut artifacts = BTreeMap::new();
    collect(&home.join("xt-art"), &home.join("xt-art"), &mut artifacts);
    let mut g = state.lock().unwrap();
    let cancelled = g.seen.cancels.iter().any(|w| g.pipelines[id].workflow == *w);
    let p = g.pipelines.get_mut(id).unwrap();
    p.artifacts = artifacts;
    p.status = if cancelled { "canceled".into() } else { "success".into() };
}

fn collect(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p: PathBuf = e.path();
        if p.is_dir() {
            collect(root, &p, out);
        } else {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            out.insert(format!("xt/{rel}"), std::fs::read(&p).unwrap());
        }
    }
}
