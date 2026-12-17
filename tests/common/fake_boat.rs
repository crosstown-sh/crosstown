//! A fake boat.dev on loopback: the sandbox, SSH key, deletion and usage calls
//! the built-in driver makes, with boat's envelopes and refusals. The machine
//! itself is the fake ssh. It never contacts boat or accepts another key.

use std::{
    collections::{BTreeMap, VecDeque},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};

use super::fake_github::{json_reply, read_request, respond};

pub const KEY: &str = "boat_fixture_0123456789abcdef0123456789";
pub const IP: &str = "203.0.113.10";
const ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";

pub fn host_key(seed: u8) -> String {
    use russh::keys::{PrivateKey, ssh_key::private::Ed25519Keypair};
    let k: PrivateKey = Ed25519Keypair::from_seed(&[seed; 32]).into();
    k.public_key().to_openssh().unwrap()
}

#[derive(Clone, Debug)]
pub struct Sandbox {
    pub id: String,
    pub name: String,
    pub labels: Value,
    pub size: String,
    pub state: String,
    pub ttl: Option<u64>,
    /// GETs answered while provisioning, before the sandbox is ready.
    pub polls: u32,
    pub ssh_keys: Vec<String>,
    pub deletion: Option<String>,
    pub created: std::time::Instant,
}

#[derive(Debug)]
pub struct Operation {
    pub target: String,
    /// Polls answered `processing` before `completed`.
    pub polls: u32,
    pub done: bool,
}

#[derive(Default)]
pub struct Boat {
    pub live: BTreeMap<String, Sandbox>,
    pub deleted: BTreeMap<String, Sandbox>,
    pub operations: BTreeMap<String, Operation>,
    idempotency: BTreeMap<String, (Value, String)>,
    serial: u64,
    /// Every authenticated request, "METHOD path?query".
    pub calls: Vec<String>,
    /// Every Authorization header, valid or not.
    pub auths: Vec<String>,
    /// Create bodies with their Idempotency-Key.
    pub creates: Vec<(Value, Option<String>)>,
    /// Canned answers for the next creates: status, body, Retry-After.
    pub refuse: VecDeque<(u16, Value, Option<u64>)>,
    /// Create the next sandbox, then close without answering.
    pub drop_create_reply: bool,
    /// Host keys for the next registrations, then `host_key(1)`.
    pub host_keys: VecDeque<String>,
    pub ready_after: u32,
    pub deletion_polls: u32,
    /// Answer this many deletions 500 without acting.
    pub fail_deletes: u32,
    /// Answer deletion polls 500 after the first, leaving the operation running.
    pub stall_operations: bool,
    /// Billable seconds to report, before boat's multiplier for the size.
    pub wall_seconds: Option<f64>,
    pub page: usize,
    pub ssh_endpoint: Option<String>,
}

pub struct FakeBoat {
    pub url: String,
    pub boat: Arc<Mutex<Boat>>,
}

impl FakeBoat {
    pub fn start() -> FakeBoat {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/api/v1", listener.local_addr().unwrap().port());
        let boat = Arc::new(Mutex::new(Boat { page: 200, ..Default::default() }));
        let shared = boat.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let boat = shared.clone();
                std::thread::spawn(move || serve(stream, &boat));
            }
        });
        FakeBoat { url, boat }
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut Boat) -> T) -> T {
        f(&mut self.boat.lock().unwrap())
    }

    pub fn count(&self, prefix: &str) -> usize {
        self.with(|b| b.calls.iter().filter(|c| c.starts_with(prefix)).count())
    }

    /// Add a sandbox nobody asked this client for.
    pub fn plant(&self, name: &str, lease: &str, state: &str) -> String {
        self.with(|b| {
            let id = b.next_id();
            let labels = json!({"crosstown/lease": lease, "crosstown/account": "team"});
            b.live.insert(
                id.clone(),
                Sandbox {
                    id: id.clone(),
                    name: name.into(),
                    labels,
                    size: "default".into(),
                    state: state.into(),
                    ttl: Some(60),
                    polls: 0,
                    ssh_keys: vec![],
                    deletion: None,
                    created: std::time::Instant::now(),
                },
            );
            id
        })
    }
}

fn multiplier(size: &str) -> f64 {
    match size {
        "small" => 0.5,
        "large" => 2.0,
        "xlarge" => 0.2 / 0.036,
        _ => 1.0,
    }
}

fn error(status: u16, code: &str) -> Value {
    json!({"ok":false,"type":"sandbox.error","status":status,"code":code,"message":code,
        "error":{"code":code,"message":code,"status":status},"requestId":"req_fixture"})
}

impl Boat {
    fn next_id(&mut self) -> String {
        self.serial += 1;
        let mut n = self.serial;
        let mut tail = String::new();
        for _ in 0..8 {
            tail.push(ALPHABET[(n % 31) as usize] as char);
            n /= 31;
        }
        format!("bx_{tail}")
    }

    fn view(&self, sb: &Sandbox) -> Value {
        json!({"id":sb.id,"name":sb.name,"labels":sb.labels,"state":sb.state,"type":sb.size,
            "ttlSeconds":sb.ttl,"ip":if matches!(sb.state.as_str(),"ready"|"idle"|"running"){Value::from(IP)}else{Value::Null},
            "sshEndpoint":self.ssh_endpoint,"vcpu":4,"memoryGB":8,"billingMultiplier":multiplier(&sb.size),
            "createdAt":"2026-12-16T10:00:00Z","updatedAt":"2026-12-16T10:00:00Z","archiveAfter":null,
            "url":null,"stoppedAt":null,"dataExpiredAt":null})
    }

    fn operation(&self, op: &str) -> Value {
        let o = &self.operations[op];
        json!({"id":op,"kind":"sandbox.delete","targetId":o.target,"reason":"requested",
            "status":if o.done {"completed"} else {"processing"},"stage":"teardown","expectedBy":null,
            "attemptCount":1,"requestedAt":"2026-12-16T10:00:00Z","completedAt":null})
    }
}

fn query(path: &str) -> (String, Vec<(String, String)>) {
    let (path, q) = path.split_once('?').unwrap_or((path, ""));
    let pairs = url::form_urlencoded::parse(q.as_bytes()).into_owned().collect();
    (path.to_owned(), pairs)
}

fn serve(mut stream: TcpStream, shared: &Mutex<Boat>) {
    let Some(req) = read_request(&mut stream) else { return };
    let mut boat = shared.lock().unwrap();
    boat.auths.push(req.auth.clone().unwrap_or_default());
    if req.auth.as_deref() != Some(&format!("Bearer {KEY}")) {
        return json_reply(&mut stream, 401, error(401, "unauthorized"));
    }
    boat.calls.push(format!("{} {}", req.method, req.path));
    let header = |name: &str| req.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let (path, params) = query(&req.path);
    let Some(rest) = path.strip_prefix("/api/v1") else { return json_reply(&mut stream, 404, error(404, "not_found")) };
    let parts: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    match (req.method.as_str(), parts.as_slice()) {
        ("POST", ["sandboxes"]) => {
            let key = header("idempotency-key");
            boat.creates.push((body.clone(), key.clone()));
            if let Some(k) = &key
                && let Some((seen, id)) = boat.idempotency.get(k).cloned()
            {
                if seen != body {
                    return json_reply(&mut stream, 409, error(409, "idempotency_conflict"));
                }
                let sb = boat.live.get(&id).cloned().unwrap();
                let view = boat.view(&sb);
                return json_reply(
                    &mut stream,
                    202,
                    json!({"ok":true,"type":"sandbox.created","status":"provisioning","ttlSeconds":sb.ttl,"sandbox":view}),
                );
            }
            if let Some((status, reply, retry)) = boat.refuse.pop_front() {
                let mut headers = vec![("Content-Type", "application/json".to_owned())];
                if let Some(s) = retry {
                    headers.push(("Retry-After", s.to_string()));
                }
                return respond(&mut stream, status, &headers, reply.to_string().as_bytes());
            }
            let id = boat.next_id();
            let polls = boat.ready_after;
            let sb = Sandbox {
                id: id.clone(),
                name: body["name"].as_str().unwrap_or_default().into(),
                labels: body["labels"].clone(),
                size: body["type"].as_str().unwrap_or("default").into(),
                state: "provisioning".into(),
                ttl: body["ttlSeconds"].as_u64(),
                polls,
                ssh_keys: vec![],
                deletion: None,
                created: std::time::Instant::now(),
            };
            if let Some(k) = key {
                boat.idempotency.insert(k, (body.clone(), id.clone()));
            }
            let view = boat.view(&sb);
            boat.live.insert(id, sb.clone());
            if std::mem::take(&mut boat.drop_create_reply) {
                return;
            }
            json_reply(
                &mut stream,
                202,
                json!({"ok":true,"type":"sandbox.created","status":"provisioning","ttlSeconds":sb.ttl,"sandbox":view}),
            )
        }
        ("GET", ["sandboxes"]) => {
            let labels: Vec<(String, String)> = params
                .iter()
                .filter(|(k, _)| k == "label")
                .map(|(_, v)| {
                    let (k, v) = v.split_once('=').unwrap();
                    (k.to_owned(), v.to_owned())
                })
                .collect();
            let get = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
            if params.iter().any(|(k, _)| !matches!(k.as_str(), "label" | "name" | "state" | "limit" | "cursor")) {
                return json_reply(&mut stream, 400, error(400, "invalid_query"));
            }
            let states = get("state").unwrap();
            let matching: Vec<Value> = boat
                .live
                .values()
                .filter(|sb| labels.iter().all(|(k, v)| sb.labels[k] == v.as_str()))
                .filter(|sb| get("name").is_none_or(|n| sb.name == n))
                .filter(|sb| states.split(',').any(|s| s == sb.state))
                .map(|sb| boat.view(sb))
                .collect();
            let limit = get("limit").and_then(|l| l.parse::<usize>().ok()).unwrap_or(100).min(boat.page);
            let start = get("cursor").map_or(0, |c| c.trim_start_matches('c').parse().unwrap());
            let end = (start + limit).min(matching.len());
            let more = end < matching.len();
            json_reply(
                &mut stream,
                200,
                json!({"ok":true,"type":"sandbox.list","sandboxes":matching[start..end],
                    "pageInfo":{"nextCursor":if more {Value::from(format!("c{end}"))} else {Value::Null},"hasMore":more,"limit":limit}}),
            )
        }
        ("GET", ["sandboxes", id]) => {
            let Some(sb) = boat.live.get_mut(*id) else {
                return json_reply(&mut stream, 404, error(404, "not_found"));
            };
            if sb.state == "provisioning" {
                if sb.polls == 0 {
                    sb.state = "ready".into();
                } else {
                    sb.polls -= 1;
                }
            }
            let sb = sb.clone();
            let view = boat.view(&sb);
            json_reply(&mut stream, 200, json!({"ok":true,"type":"sandbox.info","sandbox":view}))
        }
        ("POST", ["sandboxes", id, "sshkey"]) => {
            let key = body["key"].as_str().unwrap_or_default().to_owned();
            if !key.starts_with("ssh-ed25519 ") || key.contains("PRIVATE") {
                return json_reply(&mut stream, 400, error(400, "invalid_key"));
            }
            let host = boat.host_keys.pop_front().unwrap_or_else(|| host_key(1));
            let endpoint = boat.ssh_endpoint.clone();
            let Some(sb) = boat.live.get_mut(*id) else {
                return json_reply(&mut stream, 404, error(404, "not_found"));
            };
            if !matches!(sb.state.as_str(), "ready" | "idle" | "running") {
                return json_reply(&mut stream, 409, error(409, "not_running"));
            }
            sb.ssh_keys.push(key);
            json_reply(
                &mut stream,
                200,
                json!({"ok":true,"type":"ssh_key.configured","success":true,"sshUser":"user",
                    "machineIp":IP,"sshEndpoint":endpoint,"hostKey":format!("{host} root@sandbox")}),
            )
        }
        ("DELETE", ["sandboxes", id]) => {
            if header("x-ascii-confirm-delete").as_deref() != Some(*id) {
                return json_reply(&mut stream, 409, error(409, "confirmation_required"));
            }
            if boat.fail_deletes > 0 {
                boat.fail_deletes -= 1;
                return json_reply(&mut stream, 500, error(500, "internal"));
            }
            let polls = boat.deletion_polls;
            let serial = boat.serial + 1000;
            boat.serial += 1;
            let Some(sb) = boat.live.get_mut(*id) else {
                return json_reply(&mut stream, 404, error(404, "not_found"));
            };
            let (kind, op) = match &sb.deletion {
                Some(op) => ("sandbox.deleting", op.clone()),
                None => {
                    let op = format!("bdop_{serial:032x}");
                    sb.deletion = Some(op.clone());
                    sb.state = "archiving".into();
                    ("deletion.operation", op)
                }
            };
            let target = sb.id.clone();
            boat.operations.entry(op.clone()).or_insert(Operation { target, polls, done: false });
            let view = boat.operation(&op);
            json_reply(&mut stream, 202, json!({"ok":true,"type":kind,"operation":view}))
        }
        ("GET", ["deletion-operations", op]) => {
            let stall = boat.stall_operations;
            let Some(o) = boat.operations.get_mut(*op) else {
                return json_reply(&mut stream, 404, error(404, "not_found"));
            };
            if !o.done {
                if stall {
                    return json_reply(&mut stream, 500, error(500, "internal"));
                }
                if o.polls == 0 {
                    o.done = true;
                } else {
                    o.polls -= 1;
                }
            }
            if o.done {
                let target = o.target.clone();
                if let Some(sb) = boat.live.remove(&target) {
                    boat.deleted.insert(target, sb);
                }
            }
            let view = boat.operation(op);
            json_reply(&mut stream, 200, json!({"ok":true,"type":"deletion.operation","operation":view}))
        }
        ("GET", ["sandboxes", id, "usage"]) => {
            let (sb, running) = match (boat.live.get(*id), boat.deleted.get(*id)) {
                (Some(sb), _) => (sb.clone(), sb.state != "archived"),
                (None, Some(sb)) => (sb.clone(), false),
                _ => return json_reply(&mut stream, 404, error(404, "not_found")),
            };
            let m = multiplier(&sb.size);
            let wall = boat.wall_seconds.unwrap_or_else(|| sb.created.elapsed().as_secs_f64());
            json_reply(
                &mut stream,
                200,
                json!({"ok":true,"type":"sandbox.usage","sandboxId":sb.id,"sandboxType":sb.size,"billingMultiplier":m,
                    "since":null,"until":null,"seconds":wall*m,"dollars":wall*m*0.036/3600.0,"secondsPerDollar":100000,"running":running}),
            )
        }
        _ => json_reply(&mut stream, 404, error(404, "not_found")),
    }
}
