//! A fake Oracle Cloud: the instance calls xt makes (read, resize, start, soft stop),
//! each request's signature checked against the test key's public half. The machine
//! itself is the fake ssh, refused while `<vm>/down` exists, and the fake lease.

use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use serde_json::{Value, json};

use super::fake_github::{json_reply, read_request};

pub const INSTANCE: &str = "ocid1.instance.oc1.test.vm";
pub const TENANCY: &str = "ocid1.tenancy.oc1..t";
pub const USER: &str = "ocid1.user.oc1..u";
pub const KEY_PEM: &str = include_str!("../data/oci-test-key.pem");
pub const FINGERPRINT: &str = include_str!("../data/oci-test-key.fingerprint");
const PUBLIC_B64: &str = include_str!("../data/oci-test-key.pub.b64");

#[derive(Debug, Default, Clone)]
pub struct Vm {
    pub state: String,
    pub ocpus: f64,
    pub memory_gbs: f64,
    /// Sizes Oracle has no room for: a START at one of them answers 500.
    pub no_room: Vec<f64>,
    /// STARTs answered 409 after a resize, before one is accepted.
    pub conflicts_after_resize: u32,
    pub conflicts_left: u32,
    pub usage: Option<Vec<Value>>,
}

#[derive(Default)]
pub struct Seen {
    /// (method, path with query) of every request whose signature held.
    pub calls: Vec<(String, String)>,
    /// Requests refused for a bad or missing signature.
    pub bad_signatures: u32,
    pub resizes: Vec<f64>,
}

pub struct FakeOracle {
    pub url: String,
    pub vm_dir: PathBuf,
    pub vm: Arc<Mutex<Vm>>,
    pub seen: Arc<Mutex<Seen>>,
}

pub(super) fn b64(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.trim().bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => break,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

pub(super) fn b64_encode(data: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            s.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

/// The request's signature holds: rebuilt from the headers it names, as Oracle does.
fn signed(req: &super::fake_github::Request, host: &str) -> bool {
    let Some(auth) = &req.auth else { return false };
    let field = |name: &str| {
        let start = auth.find(&format!("{name}=\""))? + name.len() + 2;
        Some(auth[start..].split('"').next()?.to_string())
    };
    let (Some(key_id), Some(names), Some(sig)) = (field("keyId"), field("headers"), field("signature")) else {
        return false;
    };
    if key_id != format!("{TENANCY}/{USER}/{}", FINGERPRINT.trim()) {
        return false;
    }
    let header = |k: &str| req.headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let mut lines = Vec::new();
    for name in names.split(' ') {
        let value = match name {
            "(request-target)" => Some(format!("{} {}", req.method.to_ascii_lowercase(), req.path)),
            "host" => Some(host.to_string()),
            other => header(other),
        };
        let Some(v) = value else { return false };
        lines.push(format!("{name}: {v}"));
    }
    let needs: &[&str] = if req.method == "GET" {
        &["date", "(request-target)", "host"]
    } else {
        &["date", "(request-target)", "host", "x-content-sha256", "content-type", "content-length"]
    };
    if needs.iter().any(|n| !names.split(' ').any(|m| m == *n)) {
        return false;
    }
    if req.method != "GET" {
        let sha = ring::digest::digest(&ring::digest::SHA256, &req.body);
        if header("x-content-sha256") != Some(b64_encode(sha.as_ref())) {
            return false;
        }
    }
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, b64(PUBLIC_B64))
        .verify(lines.join("\n").as_bytes(), &b64(&sig))
        .is_ok()
}

fn instance_json(vm: &Vm) -> Value {
    json!({
        "id": INSTANCE, "lifecycleState": vm.state, "availabilityDomain": "TTpj:TEST-AD-1",
        "shapeConfig": { "ocpus": vm.ocpus, "memoryInGBs": vm.memory_gbs },
        "metadata": { "user_data": "c2VjcmV0" },
    })
}

impl FakeOracle {
    /// An instance at this state and size. The machine is up (ssh answers) while RUNNING.
    pub fn start(root: &Path, state: &str, ocpus: f64, memory_gbs: f64) -> FakeOracle {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let vm_dir = root.join("vm");
        std::fs::create_dir_all(&vm_dir).unwrap();
        let vm = Arc::new(Mutex::new(Vm { state: state.into(), ocpus, memory_gbs, ..Default::default() }));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let fake = FakeOracle {
            url: format!("http://{host}"),
            vm_dir: vm_dir.clone(),
            vm: Arc::clone(&vm),
            seen: Arc::clone(&seen),
        };
        fake.sync_machine();
        let dir = vm_dir.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let Some(req) = read_request(&mut stream) else { continue };
                if !signed(&req, &host) {
                    seen.lock().unwrap().bad_signatures += 1;
                    json_reply(
                        &mut stream,
                        401,
                        json!({"code": "NotAuthenticated", "message": "The required information to complete authentication was not provided or was incorrect."}),
                    );
                    continue;
                }
                seen.lock().unwrap().calls.push((req.method.clone(), req.path.clone()));
                let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
                if path == "/20200107/usage" && req.method == "POST" {
                    let body: Value = serde_json::from_slice(&req.body).unwrap();
                    assert_eq!(body["tenantId"], TENANCY);
                    assert_eq!(body["groupBy"], json!(["skuPartNumber", "resourceId", "unit"]));
                    assert_eq!(body["granularity"], "DAILY");
                    assert_eq!(body["queryType"], "USAGE");
                    let Some(rows) = vm.lock().unwrap().usage.clone() else {
                        json_reply(&mut stream, 403, json!({}));
                        continue;
                    };
                    if query.is_empty() {
                        super::fake_github::respond(
                            &mut stream,
                            200,
                            &[("opc-next-page", "more/rows=".into())],
                            json!({"items":&rows[..1]}).to_string().as_bytes(),
                        );
                    } else {
                        assert_eq!(query, "page=more%2Frows%3D");
                        json_reply(&mut stream, 200, json!({"items":&rows[1..]}));
                    }
                    continue;
                }
                if path != format!("/20160918/instances/{INSTANCE}") {
                    json_reply(
                        &mut stream,
                        404,
                        json!({"code": "NotAuthorizedOrNotFound", "message": "Authorization failed or requested resource not found."}),
                    );
                    continue;
                }
                let mut v = vm.lock().unwrap();
                match (req.method.as_str(), query) {
                    ("GET", _) => json_reply(&mut stream, 200, instance_json(&v)),
                    ("PUT", _) => {
                        let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                        if v.state != "STOPPED" {
                            json_reply(&mut stream, 409, json!({"code": "Conflict", "message": "not stopped"}));
                            continue;
                        }
                        v.ocpus = body["shapeConfig"]["ocpus"].as_f64().unwrap_or(v.ocpus);
                        v.memory_gbs = body["shapeConfig"]["memoryInGBs"].as_f64().unwrap_or(v.memory_gbs);
                        v.conflicts_left = v.conflicts_after_resize;
                        seen.lock().unwrap().resizes.push(v.ocpus);
                        json_reply(&mut stream, 200, instance_json(&v));
                    }
                    ("POST", "action=START") => {
                        if v.conflicts_left > 0 {
                            v.conflicts_left -= 1;
                            json_reply(
                                &mut stream,
                                409,
                                json!({"code": "Conflict", "message": "The instance is currently being modified, try again later"}),
                            );
                        } else if v.no_room.contains(&v.ocpus) {
                            json_reply(
                                &mut stream,
                                500,
                                json!({"code": "InternalError", "message": "Out of host capacity."}),
                            );
                        } else if v.state == "STOPPED" {
                            v.state = "RUNNING".into();
                            let _ = std::fs::remove_file(dir.join("down"));
                            let _ = std::fs::write(dir.join("uptime"), "1.00 1.00\n");
                            json_reply(&mut stream, 200, instance_json(&v));
                        } else {
                            json_reply(&mut stream, 409, json!({"code": "IncorrectState", "message": "not stopped"}));
                        }
                    }
                    ("POST", "action=SOFTSTOP") => {
                        v.state = "STOPPED".into();
                        let _ = std::fs::write(dir.join("down"), "");
                        json_reply(&mut stream, 200, instance_json(&v));
                    }
                    _ => json_reply(&mut stream, 400, json!({"code": "InvalidParameter", "message": "?"})),
                }
            }
        });
        fake
    }

    /// The machine answers ssh only while the instance runs. One found running has been
    /// up a few minutes unless a test says otherwise (`up`).
    fn sync_machine(&self) {
        let down = self.vm_dir.join("down");
        if self.vm.lock().unwrap().state == "RUNNING" {
            let _ = std::fs::remove_file(down);
            if !self.vm_dir.join("uptime").exists() {
                std::fs::write(self.vm_dir.join("uptime"), "300.00 300.00\n").unwrap();
            }
        } else {
            std::fs::write(down, "").unwrap();
        }
    }

    pub fn set(&self, f: impl FnOnce(&mut Vm)) {
        f(&mut self.vm.lock().unwrap());
        self.sync_machine();
    }

    /// Say the machine has been up this long.
    pub fn up(&self, secs: u64) {
        std::fs::write(self.vm_dir.join("uptime"), format!("{secs}.42 {secs}.00\n")).unwrap();
    }

    pub fn state(&self) -> String {
        self.vm.lock().unwrap().state.clone()
    }

    pub fn calls(&self) -> Vec<String> {
        // "GET", "PUT", "POST START", "POST SOFTSTOP"
        let seen = self.seen.lock().unwrap();
        seen.calls
            .iter()
            .map(|(m, p)| p.split_once("?action=").map_or(m.clone(), |(_, a)| format!("{m} {a}")))
            .collect()
    }

    /// The target's config, for this fake: tiny prices unless the test sets its own.
    pub fn target(&self, extra: &str) -> String {
        let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        format!(
            "[targets.vm]\nkind = \"oracle\"\ninstance = \"{INSTANCE}\"\nregion = \"test-1\"\napi_url = \"{}\"\n\
             tenancy = \"{TENANCY}\"\nuser = \"{USER}\"\nfingerprint = \"{}\"\nkey_command = \"cat {}\"\n\
             shapes = [{{ ocpus = 16, memory_gbs = 32 }}, {{ ocpus = 8, memory_gbs = 16 }}]\n\
             core_hour = 0.008\ngb_hour = 0.0012\ncurrency = \"GBP\"\n\
             lease = \"bash {} {}\"\nhost = \"ci@vm\"\nwork_dir = \"{}\"\nssh = [\"{}\"]\narch = \"arm64\"\nauto = false\n{extra}",
            self.url,
            FINGERPRINT.trim(),
            tests.join("data/oci-test-key.pem").display(),
            tests.join("fake-lease").display(),
            self.vm_dir.display(),
            self.vm_dir.join("home").display(),
            tests.join("fake-ssh-vm").display(),
        )
    }
}
