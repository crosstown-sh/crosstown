//! A fake AWS on loopback: the EC2 Query API, SSM and EventBridge Scheduler
//! calls the built-in aws driver makes, plus checkip. Every signed request is
//! checked with SigV4 against the fixture's secret. The instance itself is
//! the fake ssh. It never contacts AWS.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use ring::{digest, hmac};
use serde_json::{Value, json};

use super::fake_github::{Request, read_request, respond};

pub const KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
pub const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYFIXTUREKEY";
pub const SESSION: &str = "FwoGZXIvYXdzEFIXTURESESSIONTOKEN0123456789abcdef";
pub const IP: &str = "203.0.113.10";
pub const AMI: &str = "ami-0123456789abcdef0";
const TERMINATE: &str = "arn:aws:scheduler:::aws-sdk:ec2:terminateInstances";

#[derive(Clone, Debug)]
pub struct Instance {
    pub id: String,
    pub region: String,
    pub token: String,
    pub state: String,
    pub kind: String,
    pub image: String,
    pub tags: BTreeMap<String, String>,
    pub params: BTreeMap<String, String>,
    pub user_data: String,
    /// Describes answered `pending` before `running`.
    pub polls: u32,
    /// Describes answered `shutting-down` before `terminated`.
    pub stopping: u32,
    pub launched: u64,
    pub ended: Option<u64>,
}

/// A security group: its id, tags and the CIDRs admitted to port 22.
pub type Group = (String, BTreeMap<String, String>, Vec<String>);

#[derive(Default)]
pub struct Aws {
    pub instances: BTreeMap<String, Instance>,
    /// (region, name) to the CreateSchedule body.
    pub schedules: BTreeMap<(String, String), Value>,
    pub groups: BTreeSet<String>,
    /// Every schedule ever created: region, name and body.
    pub created: Vec<(String, String, Value)>,
    /// region to (group id, tags, admitted CIDRs).
    pub security: BTreeMap<String, Group>,
    serial: u64,
    /// Every signed request, "service region METHOD path ACTION".
    pub calls: Vec<String>,
    /// Every request as received, headers and body, for secrets that must not be there.
    pub wire: Vec<String>,
    /// Requests whose signature didn't verify.
    pub unsigned: Vec<String>,
    /// Whether each signed request carried the session token.
    pub tokens: Vec<bool>,
    /// RunInstances answers to give first: status and EC2 error code.
    pub refuse: VecDeque<(u16, &'static str)>,
    /// Launch the next instance, then close without answering.
    pub drop_run_reply: bool,
    /// Actions to answer 403 once each, by EC2 action or Scheduler method.
    pub deny: Vec<String>,
    pub ready_after: u32,
    pub terminate_polls: u32,
    /// What checkip answers; None answers 503.
    pub checkip: Option<String>,
    /// Where to leave the newest instance's host and login keys for the ssh wrapper.
    pub files: Option<PathBuf>,
    /// Give the machine a host key other than the one in its user data.
    pub wrong_host_key: bool,
    pub page: usize,
    /// Accept the session token as part of the fixture credentials.
    pub session: bool,
}

pub struct FakeAws {
    pub url: String,
    pub aws: Arc<Mutex<Aws>>,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn civil(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, (rem / 3600) as u32, (rem % 3600 / 60) as u32, (rem % 60) as u32)
}

pub fn iso(secs: u64) -> String {
    let (y, m, d, h, mi, s) = civil(secs);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.000Z")
}

fn gmt(secs: u64) -> String {
    let (y, m, d, h, mi, s) = civil(secs);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02} GMT")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|v| format!("{v:02x}")).collect()
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

pub fn b64decode(text: &str) -> Vec<u8> {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes().filter(|c| *c != b'=' && !c.is_ascii_whitespace()) {
        acc = (acc << 6) | ABC.iter().position(|x| *x == c).unwrap() as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

pub fn host_key(seed: u8) -> String {
    use russh::keys::{PrivateKey, ssh_key::private::Ed25519Keypair};
    let k: PrivateKey = Ed25519Keypair::from_seed(&[seed; 32]).into();
    k.public_key().to_openssh().unwrap()
}

/// Check SigV4 as AWS does: rebuild the canonical request from what arrived.
fn verify(req: &Request, secret: &str, session: bool) -> Result<(String, String, bool), String> {
    let auth = req.auth.as_deref().ok_or("no authorization")?;
    let rest = auth.strip_prefix("AWS4-HMAC-SHA256 Credential=").ok_or("algorithm")?;
    let (credential, rest) = rest.split_once(", SignedHeaders=").ok_or("signed headers")?;
    let (signed, signature) = rest.split_once(", Signature=").ok_or("signature")?;
    let scope: Vec<&str> = credential.split('/').collect();
    let [id, day, region, service, "aws4_request"] = scope.as_slice() else { return Err("scope".into()) };
    if *id != KEY_ID {
        return Err("key id".into());
    }
    let header = |name: &str| req.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let date = header("x-amz-date").ok_or("date")?;
    if !date.starts_with(day) {
        return Err("date scope".into());
    }
    let token = header("x-amz-security-token");
    if session != (token.as_deref() == Some(SESSION)) || (token.is_some() && !signed.contains("x-amz-security-token")) {
        return Err("session token".into());
    }
    for required in ["host", "x-amz-date"] {
        if !signed.split(';').any(|s| s == required) {
            return Err(format!("{required} unsigned"));
        }
    }
    let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
    let uri: Vec<String> = path.split('/').map(encode).collect();
    let mut pairs: Vec<(String, String)> =
        url::form_urlencoded::parse(query.as_bytes()).map(|(k, v)| (encode(&k), encode(&v))).collect();
    pairs.sort();
    let query: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut canonical_headers = String::new();
    for name in signed.split(';') {
        let value = header(name).ok_or(format!("missing signed header {name}"))?;
        canonical_headers.push_str(&format!("{name}:{}\n", value.split_whitespace().collect::<Vec<_>>().join(" ")));
    }
    let payload = hex(digest::digest(&digest::SHA256, &req.body).as_ref());
    let canonical =
        format!("{}\n{}\n{}\n{canonical_headers}\n{signed}\n{payload}", req.method, uri.join("/"), query.join("&"));
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{date}\n{day}/{region}/{service}/aws4_request\n{}",
        hex(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref())
    );
    let mac = |k: &[u8], v: &str| hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, k), v.as_bytes());
    let mut key = mac(format!("AWS4{secret}").as_bytes(), day);
    for part in [*region, *service, "aws4_request"] {
        key = mac(key.as_ref(), part);
    }
    if hex(mac(key.as_ref(), &to_sign).as_ref()) != signature {
        return Err("signature mismatch".into());
    }
    Ok((region.to_string(), service.to_string(), token.is_some()))
}

impl FakeAws {
    pub fn start() -> FakeAws {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let aws = Arc::new(Mutex::new(Aws { page: 1000, checkip: Some("198.51.100.7".into()), ..Default::default() }));
        let shared = aws.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let aws = shared.clone();
                std::thread::spawn(move || serve(stream, &aws));
            }
        });
        FakeAws { url, aws }
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut Aws) -> T) -> T {
        f(&mut self.aws.lock().unwrap())
    }

    pub fn count(&self, needle: &str) -> usize {
        self.with(|a| a.calls.iter().filter(|c| c.contains(needle)).count())
    }

    /// An instance nobody asked this client for.
    pub fn plant(&self, region: &str, name: &str, account: &str, lease: &str) -> String {
        self.with(|a| {
            let id = a.next_id();
            let tags = BTreeMap::from([
                ("Name".to_owned(), name.to_owned()),
                ("crosstown:account".to_owned(), account.to_owned()),
                ("crosstown:lease".to_owned(), lease.to_owned()),
            ]);
            a.instances.insert(
                id.clone(),
                Instance {
                    id: id.clone(),
                    region: region.into(),
                    token: name.into(),
                    state: "running".into(),
                    kind: "t3.micro".into(),
                    image: AMI.into(),
                    tags,
                    params: BTreeMap::new(),
                    user_data: String::new(),
                    polls: 0,
                    stopping: 0,
                    launched: now(),
                    ended: None,
                },
            );
            id
        })
    }

    /// A schedule nobody asked this client for.
    pub fn plant_schedule(&self, region: &str, name: &str, account: &str, instance: &str) {
        self.with(|a| {
            a.groups.insert(region.into());
            a.schedules.insert(
                (region.into(), name.into()),
                json!({"Description": format!("Crosstown account={account} lease=other instance={instance}"),
                    "Target": {"Arn": TERMINATE, "Input": json!({"InstanceIds":[instance]}).to_string()}}),
            );
        })
    }
}

impl Aws {
    fn next_id(&mut self) -> String {
        self.serial += 1;
        format!("i-{:017x}", 0x0abc_0000_0000_0000u64 + self.serial)
    }

    fn denied(&mut self, what: &str) -> bool {
        match self.deny.iter().position(|d| d == what) {
            Some(i) => {
                self.deny.remove(i);
                true
            }
            None => false,
        }
    }

    /// One describe: instances advance through their states as they're watched.
    fn observe(&mut self, id: &str) -> Instance {
        let i = self.instances.get_mut(id).unwrap();
        match i.state.as_str() {
            "pending" if i.polls == 0 => i.state = "running".into(),
            "pending" => i.polls -= 1,
            "shutting-down" if i.stopping == 0 => i.state = "terminated".into(),
            "shutting-down" => i.stopping -= 1,
            _ => {}
        }
        i.clone()
    }
}

fn error_xml(code: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Response><Errors><Error><Code>{code}</Code><Message>{code} for {KEY_ID}</Message></Error></Errors><RequestID>ea966190-f9aa-478e-9ede-example</RequestID></Response>"
    )
}

fn xml(stream: &mut TcpStream, status: u16, body: &str) {
    respond(stream, status, &[("Content-Type", "text/xml;charset=UTF-8".into())], body.as_bytes());
}

fn rest_error(stream: &mut TcpStream, status: u16, kind: &str) {
    let body = json!({"Message": format!("{kind}: request by {KEY_ID}")}).to_string();
    respond(
        stream,
        status,
        &[
            ("Content-Type", "application/json".into()),
            ("x-amzn-ErrorType", format!("{kind}:http://internal.amazon.com/coral/com.amazonaws.chronos/")),
        ],
        body.as_bytes(),
    );
}

fn item_xml(i: &Instance) -> String {
    let tags: String = i.tags.iter().map(|(k, v)| format!("<item><key>{k}</key><value>{v}</value></item>")).collect();
    let code = match i.state.as_str() {
        "pending" => 0,
        "running" => 16,
        "shutting-down" => 32,
        "terminated" => 48,
        _ => 80,
    };
    let reason = i.ended.map(|t| format!("User initiated ({})", gmt(t))).unwrap_or_default();
    let ip = if i.state == "running" { format!("<ipAddress>{IP}</ipAddress>") } else { String::new() };
    format!(
        "<item><instanceId>{}</instanceId><imageId>{}</imageId><instanceState><code>{code}</code><name>{}</name></instanceState>\
         <reason>{reason}</reason><instanceType>{}</instanceType><launchTime>{}</launchTime>{ip}\
         <clientToken>{}</clientToken><architecture>x86_64</architecture><tagSet>{tags}</tagSet></item>",
        i.id,
        i.image,
        i.state,
        i.kind,
        iso(i.launched),
        i.token
    )
}

fn serve(mut stream: TcpStream, shared: &Mutex<Aws>) {
    let Some(req) = read_request(&mut stream) else { return };
    let mut aws = shared.lock().unwrap();
    aws.wire.push(format!(
        "{} {}\n{}\n{}",
        req.method,
        req.path,
        req.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n"),
        String::from_utf8_lossy(&req.body)
    ));
    if req.path.starts_with("/checkip/") {
        aws.calls.push("checkip".into());
        return match aws.checkip.clone() {
            Some(ip) => {
                respond(&mut stream, 200, &[("Content-Type", "text/plain".into())], format!("{ip}\n").as_bytes())
            }
            None => respond(&mut stream, 503, &[], b"unavailable"),
        };
    }
    let session = aws.session;
    let (region, service, token) = match verify(&req, SECRET, session) {
        Ok(v) => v,
        Err(why) => {
            aws.unsigned.push(format!("{} {}: {why}", req.method, req.path));
            if req.path.starts_with("/ec2/") {
                return xml(&mut stream, 401, &error_xml("AuthFailure"));
            }
            return rest_error(&mut stream, 403, "UnrecognizedClientException");
        }
    };
    aws.tokens.push(token);
    let prefix = format!("/{service}/{region}");
    let Some(path) = req.path.strip_prefix(&prefix).map(str::to_owned) else {
        aws.unsigned.push(format!("scope differs from path {}", req.path));
        return rest_error(&mut stream, 403, "InvalidSignatureException");
    };
    match service.as_str() {
        "ec2" => ec2(&mut stream, &mut aws, &region, &req),
        "ssm" => ssm(&mut stream, &mut aws, &region, &req),
        "scheduler" => scheduler(&mut stream, &mut aws, &region, &req, &path),
        _ => rest_error(&mut stream, 404, "UnknownService"),
    }
}

fn ssm(stream: &mut TcpStream, aws: &mut Aws, region: &str, req: &Request) {
    let header = |name: &str| req.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
    aws.calls.push(format!("ssm {region} {}", body["Name"].as_str().unwrap_or_default()));
    if header("x-amz-target").as_deref() != Some("AmazonSSM.GetParameter")
        || header("content-type").as_deref() != Some("application/x-amz-json-1.1")
    {
        return rest_error(stream, 400, "InvalidAction");
    }
    let name = body["Name"].as_str().unwrap_or_default();
    let ok = name.starts_with("/aws/service/canonical/ubuntu/server/26.04/stable/current/")
        && (name.contains("/amd64/") || name.contains("/arm64/"))
        && name.ends_with("/hvm/ebs-gp3/ami-id");
    if !ok {
        let body = json!({"__type": "ParameterNotFound", "message": "no such parameter"}).to_string();
        return respond(stream, 400, &[("Content-Type", "application/x-amz-json-1.1".into())], body.as_bytes());
    }
    let reply = json!({"Parameter": {"Name": name, "Type": "String", "Value": AMI, "Version": 7, "DataType": "aws:ec2:image",
        "ARN": format!("arn:aws:ssm:{region}::parameter{name}")}});
    respond(stream, 200, &[("Content-Type", "application/x-amz-json-1.1".into())], reply.to_string().as_bytes());
}

fn ec2(stream: &mut TcpStream, aws: &mut Aws, region: &str, req: &Request) {
    let header = |name: &str| req.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    if req.method != "POST"
        || header("content-type").as_deref() != Some("application/x-www-form-urlencoded; charset=utf-8")
        || !header("authorization").unwrap_or_default().contains("content-type")
    {
        return xml(stream, 400, &error_xml("InvalidAction"));
    }
    let params: BTreeMap<String, String> = url::form_urlencoded::parse(&req.body).into_owned().collect();
    let action = params.get("Action").cloned().unwrap_or_default();
    aws.calls.push(format!("ec2 {region} {action}"));
    if params.get("Version").map(String::as_str) != Some("2016-11-15") {
        return xml(stream, 400, &error_xml("InvalidParameterValue"));
    }
    if aws.denied(&action) {
        return xml(stream, 403, &error_xml("UnauthorizedOperation"));
    }
    let wrap = |name: &str, inner: &str| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<{name}Response xmlns=\"http://ec2.amazonaws.com/doc/2016-11-15/\"><requestId>59dbff89-35bd-4eac-99ed-be587EXAMPLE</requestId>{inner}</{name}Response>"
        )
    };
    match action.as_str() {
        "DescribeSecurityGroups" => {
            let name = params.get("GroupName.1").cloned().unwrap_or_default();
            let Some((id, tags, cidrs)) = aws.security.get(region).filter(|_| name.starts_with("crosstown-")) else {
                return xml(stream, 400, &error_xml("InvalidGroup.NotFound"));
            };
            let tags: String =
                tags.iter().map(|(k, v)| format!("<item><key>{k}</key><value>{v}</value></item>")).collect();
            let ranges: String = cidrs.iter().map(|c| format!("<item><cidrIp>{c}</cidrIp></item>")).collect();
            let rules = if cidrs.is_empty() {
                String::new()
            } else {
                format!(
                    "<item><ipProtocol>tcp</ipProtocol><fromPort>22</fromPort><toPort>22</toPort><groups/><ipRanges>{ranges}</ipRanges><ipv6Ranges/><prefixListIds/></item>"
                )
            };
            let body = format!(
                "<securityGroupInfo><item><ownerId>123456789012</ownerId><groupId>{id}</groupId><groupName>{name}</groupName>\
                 <groupDescription>x</groupDescription><vpcId>vpc-1a2b3c4d</vpcId><ipPermissions>{rules}</ipPermissions>\
                 <ipPermissionsEgress/><tagSet>{tags}</tagSet></item></securityGroupInfo>"
            );
            xml(stream, 200, &wrap("DescribeSecurityGroups", &body))
        }
        "CreateSecurityGroup" => {
            if aws.security.contains_key(region) {
                return xml(stream, 400, &error_xml("InvalidGroup.Duplicate"));
            }
            let mut tags = BTreeMap::new();
            for n in 1..10 {
                if let (Some(k), Some(v)) = (
                    params.get(&format!("TagSpecification.1.Tag.{n}.Key")),
                    params.get(&format!("TagSpecification.1.Tag.{n}.Value")),
                ) {
                    tags.insert(k.clone(), v.clone());
                }
            }
            let id = format!("sg-{:017x}", 0x0def_0000_0000u64 + aws.security.len() as u64);
            aws.security.insert(region.into(), (id.clone(), tags, vec![]));
            xml(stream, 200, &wrap("CreateSecurityGroup", &format!("<return>true</return><groupId>{id}</groupId>")))
        }
        "AuthorizeSecurityGroupIngress" => {
            let Some((id, _, cidrs)) = aws.security.get_mut(region) else {
                return xml(stream, 400, &error_xml("InvalidGroup.NotFound"));
            };
            let ok = params.get("GroupId") == Some(id)
                && params.get("IpPermissions.1.IpProtocol").map(String::as_str) == Some("tcp")
                && params.get("IpPermissions.1.FromPort").map(String::as_str) == Some("22")
                && params.get("IpPermissions.1.ToPort").map(String::as_str) == Some("22");
            let cidr = params.get("IpPermissions.1.IpRanges.1.CidrIp").cloned().unwrap_or_default();
            if !ok || !cidr.ends_with("/32") {
                return xml(stream, 400, &error_xml("InvalidParameterValue"));
            }
            if cidrs.contains(&cidr) {
                return xml(stream, 400, &error_xml("InvalidPermission.Duplicate"));
            }
            cidrs.push(cidr);
            xml(stream, 200, &wrap("AuthorizeSecurityGroupIngress", "<return>true</return>"))
        }
        "RunInstances" => {
            let token = params.get("ClientToken").cloned().unwrap_or_default();
            if let Some(existing) = aws.instances.values().find(|i| i.token == token && i.region == region).cloned() {
                let body = format!("<instancesSet>{}</instancesSet>", item_xml(&existing));
                return xml(stream, 200, &wrap("RunInstances", &body));
            }
            if let Some((status, code)) = aws.refuse.pop_front() {
                return xml(stream, status, &error_xml(code));
            }
            let required = [
                ("MinCount", "1"),
                ("MaxCount", "1"),
                ("InstanceInitiatedShutdownBehavior", "terminate"),
                ("MetadataOptions.HttpTokens", "required"),
            ];
            if required.iter().any(|(k, v)| params.get(*k).map(String::as_str) != Some(v))
                || aws.security.get(region).map(|g| &g.0) != params.get("SecurityGroupId.1")
            {
                return xml(stream, 400, &error_xml("InvalidParameterCombination"));
            }
            let mut tags = BTreeMap::new();
            for n in 1..10 {
                if let (Some(k), Some(v)) = (
                    params.get(&format!("TagSpecification.1.Tag.{n}.Key")),
                    params.get(&format!("TagSpecification.1.Tag.{n}.Value")),
                ) {
                    tags.insert(k.clone(), v.clone());
                }
            }
            let user_data =
                String::from_utf8(b64decode(params.get("UserData").map(String::as_str).unwrap_or_default()))
                    .unwrap_or_default();
            if let Some(dir) = &aws.files {
                let line = |prefix: &str| {
                    user_data.lines().find_map(|l| l.trim_start().strip_prefix(prefix)).unwrap_or_default().to_owned()
                };
                let host = if aws.wrong_host_key { host_key(9) } else { line("ed25519_public: ") };
                std::fs::write(dir.join("machine-host-key"), host).unwrap();
                std::fs::write(dir.join("machine-login-key"), format!("ssh-ed25519 {}", line("- ssh-ed25519 ")))
                    .unwrap();
                std::fs::write(dir.join("machine-user-data"), &user_data).unwrap();
            }
            let id = aws.next_id();
            let instance = Instance {
                id: id.clone(),
                region: region.into(),
                token,
                state: "pending".into(),
                kind: params.get("InstanceType").cloned().unwrap_or_default(),
                image: params.get("ImageId").cloned().unwrap_or_default(),
                tags,
                params: params.clone(),
                user_data,
                polls: aws.ready_after,
                stopping: aws.terminate_polls,
                launched: now(),
                ended: None,
            };
            let body = format!("<instancesSet>{}</instancesSet>", item_xml(&instance));
            aws.instances.insert(id, instance);
            if std::mem::take(&mut aws.drop_run_reply) {
                return;
            }
            xml(stream, 200, &wrap("RunInstances", &body))
        }
        "DescribeInstances" => {
            let mut matched: Vec<String> =
                aws.instances.values().filter(|i| i.region == region).map(|i| i.id.clone()).collect();
            if let Some(id) = params.get("InstanceId.1") {
                if !matched.contains(id) {
                    return xml(stream, 400, &error_xml("InvalidInstanceID.NotFound"));
                }
                matched = vec![id.clone()];
            }
            for n in 1..10 {
                let Some(name) = params.get(&format!("Filter.{n}.Name")) else { break };
                let values: Vec<String> =
                    (1..10).filter_map(|m| params.get(&format!("Filter.{n}.Value.{m}")).cloned()).collect();
                matched.retain(|id| {
                    let i = &aws.instances[id];
                    match name.as_str() {
                        "client-token" => values.contains(&i.token),
                        "instance-state-name" => values.contains(&i.state),
                        "tag-key" => values.iter().any(|v| i.tags.contains_key(v)),
                        n => n.strip_prefix("tag:").is_some_and(|k| i.tags.get(k).is_some_and(|v| values.contains(v))),
                    }
                });
            }
            let start: usize = params.get("NextToken").and_then(|t| t.strip_prefix("page-")?.parse().ok()).unwrap_or(0);
            let size = if params.contains_key("MaxResults") { aws.page } else { usize::MAX };
            let page: Vec<String> = matched.iter().skip(start).take(size).cloned().collect();
            let next = if start.saturating_add(size) < matched.len() {
                format!("<nextToken>page-{}</nextToken>", start + size)
            } else {
                String::new()
            };
            let items: String = page.iter().map(|id| item_xml(&aws.observe(id))).collect();
            let body = format!(
                "<reservationSet><item><reservationId>r-0123456789abcdef0</reservationId><ownerId>123456789012</ownerId>\
                 <instancesSet>{items}</instancesSet></item></reservationSet>{next}"
            );
            xml(stream, 200, &wrap("DescribeInstances", &body))
        }
        "TerminateInstances" => {
            let id = params.get("InstanceId.1").cloned().unwrap_or_default();
            let Some(i) = aws.instances.get_mut(&id).filter(|i| i.region == region) else {
                return xml(stream, 400, &error_xml("InvalidInstanceID.NotFound"));
            };
            if !matches!(i.state.as_str(), "shutting-down" | "terminated") {
                i.state = "shutting-down".into();
                i.ended = Some(now());
            }
            let body = format!(
                "<instancesSet><item><instanceId>{id}</instanceId><currentState><code>32</code><name>{}</name></currentState>\
                 <previousState><code>16</code><name>running</name></previousState></item></instancesSet>",
                i.state
            );
            xml(stream, 200, &wrap("TerminateInstances", &body))
        }
        _ => xml(stream, 400, &error_xml("InvalidAction")),
    }
}

fn scheduler(stream: &mut TcpStream, aws: &mut Aws, region: &str, req: &Request, path: &str) {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let params: BTreeMap<String, String> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    aws.calls.push(format!("scheduler {region} {} {path}", req.method));
    if aws.denied(&format!("{} {}", req.method, parts[0])) {
        return rest_error(stream, 403, "AccessDeniedException");
    }
    let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
    let ok = |stream: &mut TcpStream, v: Value| {
        respond(stream, 200, &[("Content-Type", "application/json".into())], v.to_string().as_bytes())
    };
    match (req.method.as_str(), parts.as_slice()) {
        ("GET", ["schedule-groups", name]) => {
            if *name == "crosstown" && aws.groups.contains(region) {
                ok(
                    stream,
                    json!({"Name": name, "State": "ACTIVE", "Arn": format!("arn:aws:scheduler:{region}:123456789012:schedule-group/{name}")}),
                )
            } else {
                rest_error(stream, 404, "ResourceNotFoundException")
            }
        }
        ("POST", ["schedule-groups", name]) => {
            if *name != "crosstown" {
                return rest_error(stream, 400, "ValidationException");
            }
            if !aws.groups.insert(region.into()) {
                return rest_error(stream, 409, "ConflictException");
            }
            ok(
                stream,
                json!({"ScheduleGroupArn": format!("arn:aws:scheduler:{region}:123456789012:schedule-group/{name}")}),
            )
        }
        ("POST", ["schedules", name]) => {
            let valid = body["GroupName"] == "crosstown"
                && aws.groups.contains(region)
                && body["ActionAfterCompletion"] == "DELETE"
                && body["ClientToken"] == *name
                && body["FlexibleTimeWindow"]["Mode"] == "OFF"
                && body["ScheduleExpressionTimezone"] == "UTC"
                && body["ScheduleExpression"].as_str().is_some_and(|e| e.starts_with("at(20") && e.ends_with(')'))
                && body["Target"]["Arn"] == TERMINATE
                && body["Target"]["RoleArn"].as_str().is_some_and(|r| r.starts_with("arn:aws:iam::"));
            if !valid {
                return rest_error(stream, 400, "ValidationException");
            }
            let key = (region.to_owned(), (*name).to_owned());
            if aws.schedules.contains_key(&key) {
                return rest_error(stream, 409, "ConflictException");
            }
            aws.created.push((region.to_owned(), (*name).to_owned(), body.clone()));
            aws.schedules.insert(key, body);
            ok(
                stream,
                json!({"ScheduleArn": format!("arn:aws:scheduler:{region}:123456789012:schedule/crosstown/{name}")}),
            )
        }
        ("GET", ["schedules", name]) => {
            if params.get("groupName").map(String::as_str) != Some("crosstown") {
                return rest_error(stream, 400, "ValidationException");
            }
            match aws.schedules.get(&(region.to_owned(), (*name).to_owned())) {
                Some(s) => {
                    let mut v = s.clone();
                    v["Name"] = (*name).into();
                    v["GroupName"] = "crosstown".into();
                    v["State"] = "ENABLED".into();
                    v["Arn"] = format!("arn:aws:scheduler:{region}:123456789012:schedule/crosstown/{name}").into();
                    if let Some(t) = v.get_mut("Target").and_then(Value::as_object_mut) {
                        t.remove("RetryPolicy");
                    }
                    ok(stream, v)
                }
                None => rest_error(stream, 404, "ResourceNotFoundException"),
            }
        }
        ("DELETE", ["schedules", name]) => {
            if params.get("groupName").map(String::as_str) != Some("crosstown") || !params.contains_key("clientToken") {
                return rest_error(stream, 400, "ValidationException");
            }
            match aws.schedules.remove(&(region.to_owned(), (*name).to_owned())) {
                Some(_) => ok(stream, json!({})),
                None => rest_error(stream, 404, "ResourceNotFoundException"),
            }
        }
        ("GET", ["schedules"]) => {
            let prefix = params.get("NamePrefix").cloned().unwrap_or_default();
            if params.get("ScheduleGroup").map(String::as_str) != Some("crosstown") {
                return rest_error(stream, 400, "ValidationException");
            }
            let names: Vec<String> = aws
                .schedules
                .keys()
                .filter(|(r, n)| r == region && n.starts_with(&prefix))
                .map(|(_, n)| n.clone())
                .collect();
            let start: usize =
                params.get("NextToken").and_then(|t| t.strip_prefix("next+/")?.parse().ok()).unwrap_or(0);
            let size = aws.page.min(100);
            let list: Vec<Value> = names
                .iter()
                .skip(start)
                .take(size)
                .map(|n| json!({"Name": n, "GroupName": "crosstown", "State": "ENABLED", "Target": {"Arn": TERMINATE}}))
                .collect();
            let mut reply = json!({"Schedules": list});
            if start + size < names.len() {
                reply["NextToken"] = format!("next+/{}", start + size).into();
            }
            ok(stream, reply)
        }
        _ => rest_error(stream, 404, "ResourceNotFoundException"),
    }
}
