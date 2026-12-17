//! Amazon EC2 Linux instances through EC2's own Query API. Each instance's
//! expiry is enforced twice. The provider's guard is an EventBridge Scheduler
//! one-time schedule that calls TerminateInstances at the claim's expiry. The
//! machine's guard is a power-off timer root sets at every boot, with the
//! instance's shutdown behaviour set to terminate. The access key signs
//! requests in this process and goes nowhere else: not to SSH, the
//! instance, a record or an error.
//!
//! Order of a create: the intent is recorded (by the caller), the schedule
//! group, security group and image are checked, RunInstances is sent once with
//! the claim's name as ClientToken, then the schedule is created. An instance
//! whose schedule can't be made is terminated at once and the acquisition
//! fails. Inspection repairs both halves for a recorded claim: a live instance
//! without a schedule gets one, and a schedule left after its instance has
//! gone is deleted.
use super::{Call, Created, Driver, Listed, Refusal};
use crate::{
    config::Target,
    external::{
        Claim, Spec,
        endpoint::{Fields, Identity},
        io::Status,
    },
    http::{Api, Method, Raw},
    proc,
    sigv4::{self, Credentials, Signer},
    state::State,
    time,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

/// The variables read when no provider login is stored, in AWS's own names.
pub(crate) const ENV: [&str; 3] = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"];
/// A provider login keeps `ACCESS_KEY_ID:SECRET_ACCESS_KEY[:SESSION_TOKEN]` under this name.
pub(crate) const LOGIN_ENV: &str = "AWS_SECRET_ACCESS_KEY";
/// The schedule group every Crosstown expiry schedule lives in.
pub(crate) const GROUP: &str = "crosstown";
const LEASE: &str = "crosstown:lease";
const ACCOUNT: &str = "crosstown:account";
const EXPIRES: &str = "crosstown:expires-at";
/// The only login on the instance. It has no sudo and no password.
pub(crate) const USER: &str = "crosstown";
const VERSION: &str = "2016-11-15";
const TERMINATE: &str = "arn:aws:scheduler:::aws-sdk:ec2:terminateInstances";
/// Canonical's current Ubuntu LTS, through AWS's public parameter.
const UBUNTU: &str = "/aws/service/canonical/ubuntu/server/26.04/stable/current";
const CHECKIP: &str = "https://checkip.amazonaws.com";
/// How long a describe may still miss a new instance after RunInstances. Past
/// the claim's expiry by this much, an instance nobody can find never ran or
/// has been terminated by its guards.
const SETTLE: u64 = 900;
/// A termination EC2 hasn't finished by then stays open for reconcile.
const TERMINATION: Duration = Duration::from_secs(300);
/// How far the provider guard may run past the claim's expiry: Scheduler
/// fires within a minute of its time, then EC2 starts shutting down.
const OVERRUN: u64 = 300;
/// At most this many addresses reach port 22 through Crosstown's group.
const MAX_ADDRESSES: usize = 40;

/// A commercial-partition region such as us-east-1. China and GovCloud use
/// other endpoints and ARNs.
fn region(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 3
        && parts[0].len() == 2
        && parts[0] != "cn"
        && parts.iter().take(2).all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase()))
        && !parts[2].is_empty()
        && parts[2].len() <= 2
        && parts[2].bytes().all(|b| b.is_ascii_digit())
}

fn instance_type(s: &str) -> bool {
    s.len() <= 64
        && s.split_once('.').is_some_and(|(family, size)| {
            [family, size]
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
        })
}

fn hex_id(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix).is_some_and(|rest| {
        matches!(rest.len(), 8 | 17) && rest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn instance_id(s: &str) -> bool {
    hex_id(s, "i-")
}

fn image_id(s: &str) -> bool {
    hex_id(s, "ami-")
}

fn group_id(s: &str) -> bool {
    hex_id(s, "sg-")
}

/// arn:aws:iam::123456789012:role/name, the role Scheduler assumes.
pub(super) fn role_arn(s: &str) -> bool {
    s.strip_prefix("arn:aws:iam::").and_then(|rest| rest.split_once(":role/")).is_some_and(|(account, path)| {
        account.len() == 12
            && account.bytes().all(|b| b.is_ascii_digit())
            && (1..=512).contains(&path.len())
            && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"+=,.@_-/".contains(&b))
            && !path.starts_with('/')
            && !path.ends_with('/')
    })
}

pub(super) fn profile_name(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// An AWS error code safe to show.
fn code(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')).then_some(s)
}

/// Crosstown's arch name for an offer's.
fn arch_name(arch: &str) -> &str {
    if arch == "x86_64" { "x64" } else { arch }
}

/// One offer: a commercial region, a Linux instance type, its arch and
/// optionally a pinned image.
pub(super) fn check_offer(offer: &BTreeMap<String, String>) -> Result<()> {
    ensure!(
        offer.keys().all(|k| matches!(k.as_str(), "region" | "type" | "arch" | "ami")),
        "aws offers take region, type, arch and optionally ami"
    );
    let r = offer.get("region").context("aws offers need a region")?;
    ensure!(region(r), "aws region must be a commercial AWS region such as us-east-1");
    let kind = offer.get("type").context("aws offers need an instance type")?;
    ensure!(instance_type(kind), "invalid EC2 instance type");
    ensure!(!kind.starts_with("mac"), "EC2 Mac instances aren't supported by the aws driver yet");
    let arch = offer.get("arch").context("aws offers need arch, x86_64 or arm64")?;
    ensure!(matches!(arch.as_str(), "x86_64" | "arm64"), "aws arch is x86_64 or arm64");
    if let Some(ami) = offer.get("ami") {
        ensure!(image_id(ami), "invalid AMI id");
    }
    Ok(())
}

pub(super) fn validate(t: &Target, spec: &Spec) -> Result<()> {
    ensure!(
        spec.env.iter().map(String::as_str).eq(ENV),
        "the aws driver reads env = [\"AWS_ACCESS_KEY_ID\", \"AWS_SECRET_ACCESS_KEY\", \"AWS_SESSION_TOKEN\"]"
    );
    for offer in std::iter::once(&t.offer).chain(&t.fallback_offers) {
        check_offer(offer)?;
        let arch = arch_name(&offer["arch"]);
        ensure!(t.arch.as_deref().is_none_or(|a| a == arch), "an aws offer's arch differs from the target's");
    }
    ensure!(t.os.as_deref().is_none_or(|os| os == "linux"), "the aws driver rents Linux instances");
    ensure!(t.user.as_deref().is_none_or(|u| u == USER), "the aws driver logs in as {USER}, leave user unset");
    ensure!(
        t.minute_rate.is_some_and(|r| r.is_finite() && r > 0.0),
        "set minute_rate for an aws target: Crosstown doesn't read AWS prices"
    );
    let role = spec.scheduler_role.as_deref().context(
        "the aws driver needs scheduler_role, the IAM role EventBridge Scheduler assumes to terminate instances",
    )?;
    ensure!(role_arn(role), "scheduler_role must be an IAM role ARN such as arn:aws:iam::123456789012:role/crosstown");
    if let Some(name) = &spec.profile {
        ensure!(profile_name(name), "invalid AWS profile name");
    }
    ensure!(spec.account.len() <= 64, "an aws account name is at most 64 characters");
    if let Some(url) = &spec.api_url {
        ensure!(super::loopback(url), "aws api_url is only for a loopback fixture");
    }
    Ok(())
}

/// `ACCESS_KEY_ID:SECRET[:SESSION_TOKEN]`, as `xt login` stores it.
fn login_keys(token: &str) -> Result<Credentials> {
    let mut parts = token.trim().split(':');
    let (Some(id), Some(secret)) = (parts.next(), parts.next()) else {
        bail!("the stored AWS sign-in must be ACCESS_KEY_ID:SECRET_ACCESS_KEY, with :SESSION_TOKEN for temporary keys")
    };
    let session = parts.next();
    ensure!(parts.next().is_none(), "the stored AWS sign-in has too many parts");
    Credentials::new(id, secret, session)
}

/// Static keys from a named profile in the shared credentials file. Other
/// sources a profile can name (SSO, credential_process, roles) aren't read.
fn profile_keys(text: &str, name: &str) -> Result<Credentials> {
    let mut found = false;
    let mut keys: BTreeMap<String, Zeroizing<String>> = BTreeMap::new();
    let mut current = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = Some(section.trim().to_owned());
            found |= section.trim() == name;
            continue;
        }
        if current.as_deref() != Some(name) {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            keys.insert(k.trim().to_ascii_lowercase(), Zeroizing::new(v.trim().to_owned()));
        }
    }
    ensure!(found, "AWS profile {name} isn't in the shared credentials file");
    for other in ["credential_process", "sso_session", "sso_start_url", "role_arn", "web_identity_token_file"] {
        ensure!(
            !keys.contains_key(other),
            "AWS profile {name} uses {other}, which xt doesn't read yet: use static keys"
        );
    }
    let id = keys.get("aws_access_key_id").with_context(|| format!("AWS profile {name} has no aws_access_key_id"))?;
    let secret = keys
        .get("aws_secret_access_key")
        .with_context(|| format!("AWS profile {name} has no aws_secret_access_key"))?;
    Credentials::new(id, secret, keys.get("aws_session_token").map(|t| t.as_str()))
}

fn env(name: &str) -> Option<Zeroizing<String>> {
    std::env::var(name).ok().filter(|v| !v.is_empty()).map(Zeroizing::new)
}

/// A stored sign-in when the connection has one, else the environment, else
/// the named profile.
fn credentials(call: &Call) -> Result<Credentials> {
    let t = call.target;
    if t.login.as_ref().is_some_and(|l| l.profile.token_env.as_deref() == Some(LOGIN_ENV)) {
        let token = crate::login::profile::adapter_secret(t, LOGIN_ENV, call.deadline, call.interruptible)?;
        return login_keys(&token);
    }
    if let Some(id) = env("AWS_ACCESS_KEY_ID") {
        let secret = env("AWS_SECRET_ACCESS_KEY").context("AWS_ACCESS_KEY_ID is set without AWS_SECRET_ACCESS_KEY")?;
        return Credentials::new(&id, &secret, env("AWS_SESSION_TOKEN").as_deref().map(|s| s.as_str()));
    }
    if let Some(name) = &call.spec.profile {
        let path = match std::env::var_os("AWS_SHARED_CREDENTIALS_FILE") {
            Some(p) => std::path::PathBuf::from(p),
            None => {
                std::path::PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?).join(".aws/credentials")
            }
        };
        let meta = std::fs::metadata(&path).with_context(|| format!("can't read {}", path.display()))?;
        ensure!(meta.len() <= 1 << 20, "{} is too large", path.display());
        let text =
            Zeroizing::new(std::fs::read_to_string(&path).with_context(|| format!("can't read {}", path.display()))?);
        return profile_keys(&text, name);
    }
    let how = match &t.login {
        Some(login) => format!("`xt login {} --token-stdin`", login.provider),
        None => "AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or a profile with static keys".into(),
    };
    bail!("no AWS credentials: provide them with {how}")
}

/// The SSH keys of one lease: Crosstown's login key and the host key the
/// instance is given at launch. They live in this process only, from the
/// create to the release, so only the process that launched an instance can
/// reach it.
struct Keys {
    login: Arc<Identity>,
    host: String,
    private: Zeroizing<String>,
    /// Why the instance was terminated during its create.
    failed: Mutex<Option<String>>,
}

static KEYS: Mutex<BTreeMap<String, Arc<Keys>>> = Mutex::new(BTreeMap::new());

fn host_pair() -> Result<(String, Zeroizing<String>)> {
    use ring::rand::{SecureRandom, SystemRandom};
    use russh::keys::{
        PrivateKey,
        ssh_key::{LineEnding, private::Ed25519Keypair},
    };
    let mut seed = Zeroizing::new([0u8; 32]);
    SystemRandom::new().fill(seed.as_mut()).map_err(|_| anyhow!("no entropy for an SSH host key"))?;
    let key: PrivateKey = Ed25519Keypair::from_seed(&seed).into();
    let private = Zeroizing::new(
        key.to_openssh(LineEnding::LF).map_err(|_| anyhow!("can't encode an SSH host key"))?.to_string(),
    );
    let public = key.public_key().to_openssh().map_err(|_| anyhow!("can't encode an SSH host key"))?;
    let mut words = public.split_ascii_whitespace();
    let (Some(kind), Some(data)) = (words.next(), words.next()) else { bail!("can't encode an SSH host key") };
    Ok((format!("{kind} {data}"), private))
}

fn keys_for(claim: &Claim) -> Result<Arc<Keys>> {
    let mut all = KEYS.lock().map_err(|_| anyhow!("SSH key registry poisoned"))?;
    if let Some(keys) = all.get(&claim.name) {
        return Ok(keys.clone());
    }
    let (host, private) = host_pair()?;
    let keys = Arc::new(Keys { login: Arc::new(Identity::new()?), host, private, failed: Mutex::new(None) });
    all.insert(claim.name.clone(), keys.clone());
    Ok(keys)
}

fn held(claim: &Claim) -> Option<Arc<Keys>> {
    KEYS.lock().ok()?.get(&claim.name).cloned()
}

fn forget(claim: &Claim) {
    if let Ok(mut all) = KEYS.lock() {
        all.remove(&claim.name);
    }
}

fn stamp(secs: u64) -> String {
    let (y, m, d, h, mi, s) = time::civil(secs);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}")
}

/// cloud-init for the instance: one login with this lease's key and no sudo,
/// the host key Crosstown made and will pin, and the machine's own expiry
/// guard. bootcmd runs as root at every boot, so a reboot can't outlive it.
fn user_data(claim: &Claim, keys: &Keys) -> String {
    let private: String = keys.private.lines().map(|l| format!("    {l}\n")).collect();
    let guard = format!(
        "end={}; left=$((end - $(date +%s))); \
         if [ \"$left\" -le 0 ]; then systemctl --no-block poweroff; \
         else systemd-run --unit=crosstown-expiry --on-active=\"${{left}}s\" --timer-property=AccuracySec=1s /bin/systemctl poweroff; fi; \
         iptables -C OUTPUT -d 169.254.169.254 -m owner ! --uid-owner 0 -j REJECT 2>/dev/null \
         || iptables -I OUTPUT -d 169.254.169.254 -m owner ! --uid-owner 0 -j REJECT",
        claim.expires_at
    );
    format!(
        "#cloud-config\n\
         users:\n  - name: {USER}\n    shell: /bin/bash\n    lock_passwd: true\n    ssh_authorized_keys:\n      - {login}\n\
         disable_root: true\n\
         ssh_pwauth: false\n\
         ssh_deletekeys: true\n\
         ssh_genkeytypes: []\n\
         ssh_keys:\n  ed25519_private: |\n{private}  ed25519_public: {host}\n\
         bootcmd:\n  - [sh, -c, '{guard}']\n",
        login = keys.login.public.trim(),
        host = keys.host,
    )
}

/// An XML element with its text and children, enough for EC2's replies.
#[derive(Debug, Default)]
struct Node {
    name: String,
    text: String,
    children: Vec<Node>,
}

impl Node {
    fn parse(xml: &[u8]) -> Result<Node> {
        use quick_xml::{Reader, events::Event};
        let mut reader = Reader::from_reader(xml);
        reader.config_mut().expand_empty_elements = true;
        reader.config_mut().check_comments = true;
        let mut stack = vec![Node::default()];
        let mut elements = 0usize;
        loop {
            let text = match reader.read_event()? {
                Event::Start(tag) => {
                    elements += 1;
                    ensure!(stack.len() <= 32 && elements <= 200_000, "EC2 reply too large");
                    let name = std::str::from_utf8(tag.local_name().as_ref())?.to_owned();
                    stack.push(Node { name, ..Node::default() });
                    continue;
                }
                Event::End(_) => {
                    let node = stack.pop().context("unbalanced EC2 reply")?;
                    stack.last_mut().context("unbalanced EC2 reply")?.children.push(node);
                    continue;
                }
                Event::Text(t) => t.decode()?.into_owned(),
                Event::CData(t) => t.decode()?.into_owned(),
                Event::GeneralRef(r) => match r.resolve_char_ref()? {
                    Some(ch) => ch.to_string(),
                    None => quick_xml::escape::resolve_predefined_entity(&r.decode()?)
                        .context("unknown XML entity")?
                        .to_owned(),
                },
                Event::DocType(_) => bail!("EC2 replies carry no DTD"),
                Event::Eof => break,
                _ => continue,
            };
            let node = stack.last_mut().context("unbalanced EC2 reply")?;
            ensure!(node.text.len() + text.len() <= 1 << 20, "EC2 reply too large");
            node.text.push_str(&text);
        }
        ensure!(stack.len() == 1, "incomplete EC2 reply");
        let mut root = stack.pop().unwrap_or_default();
        ensure!(root.children.len() == 1 && root.text.trim().is_empty(), "expected one EC2 reply element");
        root.children.pop().context("empty EC2 reply")
    }

    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.child(name).map(|c| c.text.trim()).filter(|t| !t.is_empty())
    }

    /// The `item` elements of a set such as instancesSet.
    fn items<'a>(&'a self, set: &str) -> impl Iterator<Item = &'a Node> {
        self.child(set).into_iter().flat_map(|s| s.children.iter().filter(|c| c.name == "item"))
    }

    fn tags(&self) -> BTreeMap<String, String> {
        self.items("tagSet").filter_map(|t| Some((t.get("key")?.to_owned(), t.get("value")?.to_owned()))).collect()
    }
}

/// An EC2 answer: a reply document, or the error code from EC2's own envelope.
enum Answer {
    Reply(Node),
    Error(u16, String),
    Other(u16),
}

fn answer(raw: &Raw) -> Result<Answer> {
    if raw.status == 200 {
        return Ok(Answer::Reply(Node::parse(&raw.body)?));
    }
    let code = Node::parse(&raw.body).ok().and_then(|doc| {
        let error = doc.child("Errors")?.child("Error")?;
        code(error.get("Code")?).map(str::to_owned)
    });
    Ok(code.map_or(Answer::Other(raw.status), |c| Answer::Error(raw.status, c)))
}

/// A launch EC2 declined in a way another offer, or a later try, may not.
/// EC2 makes nothing when it answers RunInstances with an error.
fn refusal(code: &str) -> Option<Refusal> {
    let (retry_after, text) = match code {
        "InsufficientInstanceCapacity" => (60, "EC2 has no capacity for this instance type here"),
        "InstanceLimitExceeded" | "VcpuLimitExceeded" => {
            (600, "the AWS account's instance or vCPU limit in this region")
        }
        "RequestLimitExceeded" | "Throttling" | "ThrottlingException" => (60, "EC2's request rate limit"),
        "Unsupported" => (3600, "EC2 doesn't offer this instance type here"),
        _ => return None,
    };
    Some(Refusal { reason: format!("{text} ({code})"), capacity: true, everywhere: false, retry_after })
}

#[derive(Debug)]
struct Instance {
    id: String,
    state: String,
    token: String,
    launched: Option<u64>,
    reason: String,
    address: Option<String>,
    tags: BTreeMap<String, String>,
}

impl Instance {
    fn read(item: &Node) -> Result<Self> {
        let id = item.get("instanceId").filter(|s| instance_id(s)).context("invalid EC2 instance id")?;
        let state = item.child("instanceState").and_then(|s| s.get("name")).context("missing EC2 instance state")?;
        ensure!(
            matches!(state, "pending" | "running" | "shutting-down" | "terminated" | "stopping" | "stopped"),
            "unknown EC2 instance state"
        );
        Ok(Self {
            id: id.to_owned(),
            state: state.to_owned(),
            token: item.get("clientToken").unwrap_or_default().to_owned(),
            launched: item.get("launchTime").and_then(crate::http::parse_time),
            reason: item.get("reason").unwrap_or_default().to_owned(),
            address: item.get("ipAddress").and_then(|a| a.parse::<std::net::Ipv4Addr>().ok()).map(|a| a.to_string()),
            tags: item.tags(),
        })
    }

    fn gone(&self) -> bool {
        matches!(self.state.as_str(), "shutting-down" | "terminated")
    }
}

/// When EC2 began terminating an instance, from its state transition reason,
/// "User initiated (2026-12-17 10:00:00 GMT)". EC2 doesn't document the
/// format, so anything else gives no time.
fn ended(reason: &str) -> Option<u64> {
    let inner = reason.rsplit_once('(')?.1.strip_suffix(" GMT)")?;
    let (date, clock) = inner.split_once(' ')?;
    let ok = date.len() == 10 && clock.len() == 8 && inner.bytes().all(|b| b.is_ascii_digit() || b" -:".contains(&b));
    ok.then(|| crate::http::parse_time(&format!("{date}T{clock}Z"))).flatten()
}

/// Seconds to book: EC2 bills Linux per second with a one-minute minimum,
/// from launch to the start of termination. Without both times the whole
/// reservation counts (rule 3.9).
fn charge(bound: u64, instance: &Instance) -> Result<u64> {
    let (Some(start), Some(end)) = (instance.launched, ended(&instance.reason)) else { return Ok(bound) };
    if end < start {
        return Ok(bound);
    }
    let seconds = (end - start).max(60);
    ensure!(
        seconds <= bound + OVERRUN,
        "EC2 instance {} ran {seconds}s, beyond its reserved {bound}s, check it before settling",
        instance.id
    );
    Ok(seconds.min(bound))
}

/// An expiry schedule as Scheduler describes it.
struct Schedule {
    instance: Option<String>,
}

pub(super) struct Aws<'a> {
    call: Call<'a>,
    region: String,
    ec2: Api,
    ssm: Api,
    scheduler: Api,
    checkip: Api,
}

impl<'a> Aws<'a> {
    pub(super) fn new(call: Call<'a>) -> Result<Self> {
        let region = call.offer.get("region").context("aws offers need a region")?.clone();
        let credentials = Arc::new(credentials(&call)?);
        let base = |service: &str| match &call.spec.api_url {
            Some(url) => format!("{}/{service}/{region}", url.trim_end_matches('/')),
            None => format!("https://{service}.{region}.amazonaws.com"),
        };
        let api = |service: &'static str| {
            let api = Api::aws(&base(service), Signer::new(credentials.clone(), &region, service), service);
            if !call.interruptible {
                api.for_cleanup();
            }
            api
        };
        let (ec2, ssm, scheduler) = (api("ec2"), api("ssm"), api("scheduler"));
        let checkip = match &call.spec.api_url {
            Some(url) => Api::anonymous(&format!("{}/checkip", url.trim_end_matches('/')), "checkip"),
            None => Api::anonymous(CHECKIP, "checkip"),
        };
        Ok(Self { call, region, ec2, ssm, scheduler, checkip })
    }

    fn account(&self) -> &str {
        &self.call.spec.account
    }

    fn offer(&self, key: &str) -> Result<&str> {
        self.call.offer.get(key).map(String::as_str).with_context(|| format!("aws offers need {key}"))
    }

    fn send(
        &self,
        api: &Api,
        method: Method,
        path: &str,
        body: Option<(&str, &[u8])>,
        headers: &[(&str, &str)],
        safe: bool,
    ) -> Result<Raw> {
        api.set_deadline(Some(self.call.limit()));
        let own: Vec<(String, String)> = headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        api.exchange(method, path, body, &own, safe)
    }

    /// One EC2 Query API action. `safe` marks one EC2 makes idempotent.
    fn query(&self, action: &str, params: &[(String, String)], safe: bool) -> Result<Answer> {
        let mut form = format!("Action={action}&Version={VERSION}");
        for (k, v) in params {
            form.push_str(&format!("&{}={}", sigv4::encode(k), sigv4::encode(v)));
        }
        let kind = "application/x-www-form-urlencoded; charset=utf-8";
        let raw = self.send(&self.ec2, Method::Post, "/", Some((kind, form.as_bytes())), &[], safe)?;
        answer(&raw)
    }

    /// Scheduler's REST API, JSON both ways.
    fn schedules(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        safe: bool,
    ) -> Result<(u16, Value, Option<String>)> {
        let bytes = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
        let raw =
            self.send(&self.scheduler, method, path, bytes.as_deref().map(|b| ("application/json", b)), &[], safe)?;
        let value =
            if raw.body.is_empty() { Value::Null } else { serde_json::from_slice(&raw.body).unwrap_or(Value::Null) };
        let error = raw.error_type.as_deref().and_then(code).map(str::to_owned);
        Ok((raw.status, value, error))
    }

    /// What to do about rejected credentials, without naming them.
    fn sign_in(&self) -> String {
        match &self.call.target.login {
            Some(login) => format!("Store current keys with `xt login {} --token-stdin`", login.provider),
            None => match &self.call.spec.profile {
                Some(p) => format!("Check the keys in AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or profile {p}"),
                None => "Check the keys in AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY".into(),
            },
        }
    }

    fn failure(&self, what: &str, status: u16, code: Option<&str>) -> anyhow::Error {
        let Some(c) = code else { return anyhow!("AWS answered {status} to {what}") };
        match c {
            "AuthFailure"
            | "InvalidClientTokenId"
            | "SignatureDoesNotMatch"
            | "UnrecognizedClientException"
            | "InvalidSignatureException"
            | "IncompleteSignature"
            | "MissingAuthenticationToken"
            | "ExpiredToken"
            | "ExpiredTokenException" => anyhow!("AWS rejected the credentials for {what} ({c}). {}", self.sign_in()),
            "UnauthorizedOperation" | "AccessDenied" | "AccessDeniedException" => anyhow!(
                "these AWS credentials may not make {what} ({c}). docs/aws.md lists the IAM policy Crosstown needs"
            ),
            "RequestExpired" => anyhow!("AWS refused {what} as expired ({c}): check this machine's clock"),
            "OptInRequired" => anyhow!("region {} isn't enabled for this AWS account ({c})", self.region),
            "PendingVerification" | "Blocked" => {
                anyhow!("AWS can't launch instances for this account yet ({c}). Ask AWS Support")
            }
            _ => anyhow!("AWS answered {status} ({c}) to {what}"),
        }
    }

    fn expect(&self, what: &str, answer: Answer) -> Result<Node> {
        match answer {
            Answer::Reply(doc) => Ok(doc),
            Answer::Error(status, code) => Err(self.failure(what, status, Some(&code))),
            Answer::Other(status) => Err(self.failure(what, status, None)),
        }
    }

    // ---- Instances ----

    /// Every instance a describe matches, across pages.
    fn describe(&self, params: &[(String, String)], paged: bool) -> Result<Vec<Instance>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..1000 {
            let mut all = params.to_vec();
            if paged {
                all.push(("MaxResults".into(), "1000".into()));
            }
            if let Some(t) = &token {
                all.push(("NextToken".into(), t.clone()));
            }
            let doc = match self.query("DescribeInstances", &all, true)? {
                Answer::Error(_, code) if code == "InvalidInstanceID.NotFound" => return Ok(out),
                other => self.expect("DescribeInstances", other)?,
            };
            ensure!(doc.name == "DescribeInstancesResponse", "unconfirmed EC2 instance listing");
            for reservation in doc.items("reservationSet") {
                for item in reservation.items("instancesSet") {
                    out.push(Instance::read(item)?);
                }
            }
            match doc.get("nextToken") {
                Some(next) if Some(next) != token.as_deref() && next.len() <= 4096 => token = Some(next.to_owned()),
                Some(_) => bail!("EC2 listing has more pages but no new token"),
                None => return Ok(out),
            }
        }
        bail!("EC2 listing has too many pages")
    }

    /// The claim's instance, by id or by its ClientToken after a lost reply.
    /// Never act on one without the claim's token and, while EC2 still
    /// shows them, its name, lease and account tags.
    fn instance(&self, claim: &Claim) -> Result<Option<Instance>> {
        let found = match &claim.id {
            Some(id) => {
                ensure!(instance_id(id), "invalid EC2 instance id");
                self.describe(&[("InstanceId.1".into(), id.clone())], false)?
            }
            None => self.describe(&filters(&[("client-token", &[&claim.name])]), false)?,
        };
        ensure!(found.len() <= 1, "EC2 lists two instances for one claim");
        let Some(instance) = found.into_iter().next() else { return Ok(None) };
        ensure!(claim.id.as_deref().is_none_or(|id| id == instance.id), "provider machine id changed");
        ensure!(instance.token == claim.name, "EC2 instance {} wasn't launched for this claim", instance.id);
        // Tags leave a terminated instance gradually. Those still shown must match.
        for (key, want) in [("Name", claim.name.as_str()), (LEASE, claim.lease.as_str()), (ACCOUNT, self.account())] {
            match instance.tags.get(key) {
                Some(v) => ensure!(v == want, "provider machine id, account or lease changed"),
                None => ensure!(instance.gone(), "provider machine id, account or lease changed"),
            }
        }
        Ok(Some(instance))
    }

    fn terminate(&self, id: &str) -> Result<()> {
        // TerminateInstances is idempotent, so a lost reply can be asked again.
        let answer = self.query("TerminateInstances", &[("InstanceId.1".into(), id.to_owned())], true)?;
        let doc = match answer {
            Answer::Error(_, code) if code == "InvalidInstanceID.NotFound" => return Ok(()),
            other => self.expect("TerminateInstances", other)?,
        };
        ensure!(
            doc.items("instancesSet").any(|i| i.get("instanceId") == Some(id)),
            "EC2 didn't confirm terminating {id}"
        );
        Ok(())
    }

    // ---- Schedules ----

    fn schedule_path(name: &str) -> String {
        format!("/schedules/{name}?groupName={GROUP}")
    }

    /// The claim's expiry schedule, checked against its account, lease and
    /// instance before it counts.
    fn schedule(&self, claim: &Claim) -> Result<Option<Schedule>> {
        let (status, v, error) = self.schedules(Method::Get, &Self::schedule_path(&claim.name), None, true)?;
        match status {
            200 => {}
            404 => return Ok(None),
            _ => return Err(self.failure("scheduler:GetSchedule", status, error.as_deref())),
        }
        ensure!(v["Name"] == claim.name.as_str() && v["GroupName"] == GROUP, "unconfirmed expiry schedule");
        let (account, lease, instance) = description(v["Description"].as_str().unwrap_or_default());
        ensure!(
            account.as_deref() == Some(self.account()) && lease.as_deref() == Some(claim.lease.as_str()),
            "expiry schedule {} belongs to another account or lease",
            claim.name
        );
        let target = target_instance(&v["Target"]);
        ensure!(target.is_some() && target == instance, "expiry schedule {} has an unexpected target", claim.name);
        ensure!(claim.id.is_none() || target == claim.id, "expiry schedule {} terminates another instance", claim.name);
        Ok(Some(Schedule { instance: target }))
    }

    /// The provider's expiry guard: terminate `id` at the claim's expiry, or
    /// soon if that has passed. The claim's name is the schedule's name and
    /// ClientToken, so a repeat finds the first.
    fn guard(&self, claim: &Claim, id: &str) -> Result<()> {
        let at = claim.expires_at.max(time::now_s() + 120);
        let body = json!({
            "ActionAfterCompletion": "DELETE",
            "ClientToken": claim.name,
            "Description": format!("Crosstown account={} lease={} instance={id}", self.account(), claim.lease),
            "FlexibleTimeWindow": {"Mode": "OFF"},
            "GroupName": GROUP,
            "ScheduleExpression": format!("at({})", stamp(at)),
            "ScheduleExpressionTimezone": "UTC",
            "State": "ENABLED",
            "Target": {
                "Arn": TERMINATE,
                "RoleArn": self.call.spec.scheduler_role.as_deref().context("missing scheduler_role")?,
                "Input": json!({"InstanceIds": [id]}).to_string(),
                "RetryPolicy": {"MaximumEventAgeInSeconds": 86_400, "MaximumRetryAttempts": 185},
            },
        });
        let (status, v, error) =
            self.schedules(Method::Post, &format!("/schedules/{}", claim.name), Some(&body), true)?;
        match status {
            200 => {
                ensure!(v["ScheduleArn"].as_str().is_some(), "unconfirmed expiry schedule");
                Ok(())
            }
            // Made by an earlier attempt whose reply was lost: it must be the same.
            409 => {
                let mut known = claim.clone();
                known.id = Some(id.to_owned());
                self.schedule(&known)?.context("Scheduler reports a conflict but no schedule")?;
                Ok(())
            }
            _ => Err(self.failure("scheduler:CreateSchedule", status, error.as_deref())),
        }
    }

    fn unguard(&self, claim: &Claim) -> Result<()> {
        let path = format!("/schedules/{}?clientToken={}-delete&groupName={GROUP}", claim.name, claim.name);
        let (status, _, error) = self.schedules(Method::Delete, &path, None, true)?;
        match status {
            200 | 404 => {}
            _ => return Err(self.failure("scheduler:DeleteSchedule", status, error.as_deref())),
        }
        ensure!(self.schedule(claim)?.is_none(), "Scheduler still lists expiry schedule {}", claim.name);
        Ok(())
    }

    /// Every schedule in Crosstown's group with a claim's name.
    fn schedule_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..1000 {
            let mut path = format!("/schedules?MaxResults=100&NamePrefix=xt-&ScheduleGroup={GROUP}");
            if let Some(t) = &token {
                path.push_str(&format!("&NextToken={}", sigv4::encode(t)));
            }
            let (status, v, error) = self.schedules(Method::Get, &path, None, true)?;
            ensure!(status == 200, self.failure("scheduler:ListSchedules", status, error.as_deref()));
            for s in v["Schedules"].as_array().context("missing Scheduler schedule list")? {
                if s["GroupName"] == GROUP
                    && let Some(name) = s["Name"].as_str().filter(|n| super::super::machine_name(n))
                {
                    names.push(name.to_owned());
                }
            }
            match v["NextToken"].as_str() {
                Some(next) if Some(next) != token.as_deref() && next.len() <= 4096 => token = Some(next.to_owned()),
                Some(_) => bail!("Scheduler listing has more pages but no new token"),
                None => return Ok(names),
            }
        }
        bail!("Scheduler listing has too many pages")
    }

    fn ensure_group(&self) -> Result<()> {
        let path = format!("/schedule-groups/{GROUP}");
        let (status, _, error) = self.schedules(Method::Get, &path, None, true)?;
        match status {
            200 => return Ok(()),
            404 => {}
            _ => return Err(self.failure("scheduler:GetScheduleGroup", status, error.as_deref())),
        }
        let body = json!({"ClientToken": GROUP});
        let (status, _, error) = self.schedules(Method::Post, &path, Some(&body), true)?;
        match status {
            200 | 409 => Ok(()),
            _ => Err(self.failure("scheduler:CreateScheduleGroup", status, error.as_deref())),
        }
    }

    // ---- Launch preparation ----

    /// This machine's public IPv4 address as AWS sees it, if it can say.
    fn caller(&self) -> Option<String> {
        self.checkip.set_deadline(Some(self.call.limit()));
        let raw = self.checkip.exchange(Method::Get, "/", None, &[], true).ok().filter(|r| r.status == 200)?;
        let ip = std::str::from_utf8(&raw.body).ok()?.trim().parse::<std::net::Ipv4Addr>().ok()?;
        (!ip.is_private() && !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() && !ip.is_broadcast())
            .then(|| ip.to_string())
    }

    /// Crosstown's security group for this account in the region's default
    /// VPC, made on first use. Port 22 opens to this machine's address only.
    fn security_group(&self) -> Result<String> {
        let name = format!("crosstown-{}", self.account());
        let group = match self.find_group(&name)? {
            Some(group) => group,
            None => self.create_group(&name)?,
        };
        let id = group.get("groupId").filter(|g| group_id(g)).context("invalid EC2 security group id")?.to_owned();
        ensure!(
            group.tags().get(ACCOUNT).map(String::as_str) == Some(self.account()),
            "security group {name} ({id}) in {} isn't tagged {ACCOUNT}={}: rename or tag it",
            self.region,
            self.account()
        );
        let mut any = false;
        let mut sources = Vec::new();
        for rule in group.items("ipPermissions") {
            let protocol = rule.get("ipProtocol").unwrap_or_default();
            let port = |key: &str| rule.get(key).and_then(|p| p.parse::<i64>().ok());
            let covers = protocol == "-1"
                || (protocol == "tcp" && port("fromPort").unwrap_or(65536) <= 22 && port("toPort").unwrap_or(-1) >= 22);
            if covers {
                any = true;
                sources.extend(rule.items("ipRanges").filter_map(|r| r.get("cidrIp")).map(str::to_owned));
            }
        }
        match self.caller() {
            Some(ip) => {
                let cidr = format!("{ip}/32");
                if !sources.contains(&cidr) {
                    ensure!(
                        sources.len() < MAX_ADDRESSES,
                        "security group {id} in {} already admits {MAX_ADDRESSES} addresses to SSH: remove old ones",
                        self.region
                    );
                    self.admit(&id, &cidr)?;
                }
            }
            None => {
                ensure!(
                    any,
                    "couldn't learn this machine's public IPv4 address, so Crosstown won't open SSH. \
                     Add an inbound rule for TCP 22 from your address to security group {id} in {}",
                    self.region
                );
                eprintln!("xt: couldn't learn this machine's public IPv4 address, using {id}'s existing SSH rules");
            }
        }
        Ok(id)
    }

    fn find_group(&self, name: &str) -> Result<Option<Node>> {
        let answer = self.query("DescribeSecurityGroups", &[("GroupName.1".into(), name.to_owned())], true)?;
        let doc = match answer {
            Answer::Error(_, code) if code == "InvalidGroup.NotFound" => return Ok(None),
            other => self.expect("DescribeSecurityGroups", other)?,
        };
        let mut groups = doc.child("securityGroupInfo").into_iter().flat_map(|s| s.children.iter());
        match (groups.next(), groups.next()) {
            (None, _) => Ok(None),
            (Some(g), None) if g.get("groupName") == Some(name) => Ok(Some(clone(g))),
            _ => bail!("unexpected EC2 security group listing"),
        }
    }

    fn create_group(&self, name: &str) -> Result<Node> {
        let mut params = vec![
            ("GroupName".to_owned(), name.to_owned()),
            ("GroupDescription".to_owned(), format!("Crosstown SSH for account {}", self.account())),
            ("TagSpecification.1.ResourceType".to_owned(), "security-group".to_owned()),
        ];
        params.extend(tags("TagSpecification.1", &[("Name", name), (ACCOUNT, self.account())]));
        match self.query("CreateSecurityGroup", &params, false)? {
            // Another run made it first.
            Answer::Error(_, code) if code == "InvalidGroup.Duplicate" => {}
            Answer::Error(_, code) if code == "VPCIdNotSpecified" => {
                bail!("region {} has no default VPC, which the aws driver uses", self.region)
            }
            other => {
                self.expect("CreateSecurityGroup", other)?;
            }
        }
        self.find_group(name)?.context("EC2 made a security group it doesn't list")
    }

    fn admit(&self, id: &str, cidr: &str) -> Result<()> {
        let params = [
            ("GroupId", id),
            ("IpPermissions.1.IpProtocol", "tcp"),
            ("IpPermissions.1.FromPort", "22"),
            ("IpPermissions.1.ToPort", "22"),
            ("IpPermissions.1.IpRanges.1.CidrIp", cidr),
            ("IpPermissions.1.IpRanges.1.Description", "Crosstown client"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()));
        match self.query("AuthorizeSecurityGroupIngress", &params, true)? {
            Answer::Error(_, code) if code == "InvalidPermission.Duplicate" => Ok(()),
            other => self.expect("AuthorizeSecurityGroupIngress", other).map(drop),
        }
    }

    /// The offer's pinned image, else Canonical's current Ubuntu LTS.
    fn image(&self) -> Result<String> {
        if let Some(ami) = self.call.offer.get("ami") {
            return Ok(ami.clone());
        }
        let arch = if self.offer("arch")? == "arm64" { "arm64" } else { "amd64" };
        let body = json!({"Name": format!("{UBUNTU}/{arch}/hvm/ebs-gp3/ami-id")}).to_string();
        let raw = self.send(
            &self.ssm,
            Method::Post,
            "/",
            Some(("application/x-amz-json-1.1", body.as_bytes())),
            &[("X-Amz-Target", "AmazonSSM.GetParameter")],
            true,
        )?;
        let v: Value = serde_json::from_slice(&raw.body).unwrap_or(Value::Null);
        if raw.status != 200 {
            let kind = v["__type"].as_str().map(|t| t.rsplit('#').next().unwrap_or(t)).and_then(code);
            return Err(self.failure("ssm:GetParameter", raw.status, kind.or(raw.error_type.as_deref())));
        }
        let ami = v["Parameter"]["Value"].as_str().filter(|a| image_id(a)).context("invalid Ubuntu image parameter")?;
        Ok(ami.to_owned())
    }

    fn launch(&self, claim: &Claim, keys: &Keys, group: &str, image: &str) -> Result<Created> {
        let mut params = vec![
            ("ImageId".to_owned(), image.to_owned()),
            ("InstanceType".to_owned(), self.offer("type")?.to_owned()),
            ("MinCount".to_owned(), "1".to_owned()),
            ("MaxCount".to_owned(), "1".to_owned()),
            ("ClientToken".to_owned(), claim.name.clone()),
            ("InstanceInitiatedShutdownBehavior".to_owned(), "terminate".to_owned()),
            ("UserData".to_owned(), crate::kind::base64_encode(user_data(claim, keys).as_bytes())),
            ("SecurityGroupId.1".to_owned(), group.to_owned()),
            ("MetadataOptions.HttpTokens".to_owned(), "required".to_owned()),
            ("MetadataOptions.HttpEndpoint".to_owned(), "enabled".to_owned()),
            ("MetadataOptions.HttpPutResponseHopLimit".to_owned(), "1".to_owned()),
        ];
        let expires = format!("{}Z", stamp(claim.expires_at));
        let marks = [
            ("Name", claim.name.as_str()),
            (LEASE, claim.lease.as_str()),
            (ACCOUNT, self.account()),
            (EXPIRES, &expires),
        ];
        for (n, kind) in [(1, "instance"), (2, "volume")] {
            params.push((format!("TagSpecification.{n}.ResourceType"), kind.to_owned()));
            params.extend(tags(&format!("TagSpecification.{n}"), &marks));
        }
        // Sent once. A lost reply is found again by its ClientToken.
        match self.query("RunInstances", &params, false)? {
            Answer::Reply(doc) => {
                let mut items = doc.items("instancesSet");
                let (Some(item), None) = (items.next(), items.next()) else {
                    bail!("EC2 launched other than one instance")
                };
                let instance = Instance::read(item)?;
                ensure!(instance.token == claim.name, "EC2 launched an instance for another claim");
                Ok(Created::Id(instance.id))
            }
            Answer::Error(status, code) => {
                if let Some(refused) = refusal(&code) {
                    return Ok(Created::Refused(refused));
                }
                // EC2 checks a request before it launches anything, so its own
                // client error proves nothing started, except the one that
                // says this token already launched something.
                if (400..500).contains(&status) && code != "IdempotentParameterMismatch" {
                    let reason = self.failure("ec2:RunInstances", status, Some(&code)).to_string();
                    return Ok(Created::Refused(Refusal {
                        reason,
                        capacity: false,
                        everywhere: false,
                        retry_after: 0,
                    }));
                }
                Err(self.failure("ec2:RunInstances, which may have started an instance", status, Some(&code)))
            }
            Answer::Other(status) => {
                Err(self.failure("ec2:RunInstances, which may have started an instance", status, None))
            }
        }
    }

    fn prepare(&self) -> Result<(String, String)> {
        self.ensure_group()?;
        let group = self.security_group()?;
        Ok((group, self.image()?))
    }

    fn endpoint(&self, claim: &Claim, instance: &Instance) -> Result<Status> {
        let keys = held(claim).context("this lease's SSH keys are held only by the xt that launched the instance")?;
        if let Some(why) = keys.failed.lock().ok().and_then(|f| f.clone()) {
            bail!("EC2 instance {} was terminated: {why}", instance.id);
        }
        match (instance.state.as_str(), &instance.address) {
            ("pending", _) => Ok(Status::Present(instance.id.clone(), Fields::none())),
            ("running", Some(ip)) => Ok(Status::Present(
                instance.id.clone(),
                Fields::provided(ip, 22, vec![keys.host.clone()], USER, keys.login.clone()),
            )),
            ("running", None) => bail!("EC2 instance {} has no public IPv4 address to reach", instance.id),
            (state, _) => bail!("EC2 instance {} is {state} before it was ready", instance.id),
        }
    }
}

fn filters(list: &[(&str, &[&str])]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (n, (name, values)) in list.iter().enumerate() {
        out.push((format!("Filter.{}.Name", n + 1), (*name).to_owned()));
        for (i, v) in values.iter().enumerate() {
            out.push((format!("Filter.{}.Value.{}", n + 1, i + 1), (*v).to_owned()));
        }
    }
    out
}

fn tags(prefix: &str, pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        out.push((format!("{prefix}.Tag.{}.Key", i + 1), (*k).to_owned()));
        out.push((format!("{prefix}.Tag.{}.Value", i + 1), (*v).to_owned()));
    }
    out
}

fn clone(node: &Node) -> Node {
    Node { name: node.name.clone(), text: node.text.clone(), children: node.children.iter().map(clone).collect() }
}

/// The account, lease and instance a schedule's description names.
fn description(text: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut words = text.split_whitespace();
    if words.next() != Some("Crosstown") {
        return (None, None, None);
    }
    let pairs: BTreeMap<&str, &str> = words.filter_map(|w| w.split_once('=')).collect();
    let get = |k: &str| pairs.get(k).map(|v| (*v).to_owned());
    (get("account"), get("lease"), get("instance").filter(|i| instance_id(i)))
}

/// The one instance a schedule's target terminates.
fn target_instance(target: &Value) -> Option<String> {
    if target["Arn"] != TERMINATE {
        return None;
    }
    let input: Value = serde_json::from_str(target["Input"].as_str()?).ok()?;
    let ids = input["InstanceIds"].as_array()?;
    match ids.as_slice() {
        [id] => id.as_str().filter(|i| instance_id(i)).map(str::to_owned),
        _ => None,
    }
}

impl Driver for Aws<'_> {
    /// This account's live instances and its schedules without one, in the
    /// offer's region. Terminated instances have nothing left to sweep.
    fn list(&self) -> Result<Vec<Listed>> {
        let states: &[&str] = &["pending", "running", "shutting-down", "stopping", "stopped"];
        let all = self.describe(&filters(&[("tag-key", &[ACCOUNT]), ("instance-state-name", states)]), true)?;
        let mut names = std::collections::BTreeSet::new();
        let mut machines = Vec::new();
        for instance in all {
            let tag = |k: &str| instance.tags.get(k).cloned();
            names.insert(tag("Name").unwrap_or_default());
            if tag(ACCOUNT).as_deref() == Some(self.account()) {
                machines.push(Listed {
                    name: tag("Name").unwrap_or_default(),
                    id: instance.id,
                    lease: tag(LEASE),
                    account: tag(ACCOUNT),
                });
            }
        }
        for name in self.schedule_names()? {
            if names.contains(&name) {
                continue;
            }
            // A schedule whose instance has gone: show it with the identity it names.
            let (status, v, error) = self.schedules(Method::Get, &Self::schedule_path(&name), None, true)?;
            match status {
                200 => {}
                404 => continue,
                _ => return Err(self.failure("scheduler:GetSchedule", status, error.as_deref())),
            }
            let (account, lease, instance) = description(v["Description"].as_str().unwrap_or_default());
            if account.as_deref() == Some(self.account()) {
                let id = instance.filter(|i| Some(i) == target_instance(&v["Target"]).as_ref()).unwrap_or_default();
                machines.push(Listed { name, id, lease, account });
            }
        }
        Ok(machines)
    }

    fn create(&self, claim: &Claim) -> Result<Created> {
        ensure!(claim.expires_at > time::now_s() + 60, "provider lease expires before an instance could start");
        let keys = keys_for(claim)?;
        // Nothing has been sent that could start an instance yet, so a
        // failure here is an answer: nothing was made.
        let (group, image) = match self.prepare() {
            Ok(prepared) => prepared,
            Err(e) => {
                forget(claim);
                let reason = format!("{e:#}");
                return Ok(Created::Refused(Refusal { reason, capacity: false, everywhere: false, retry_after: 0 }));
            }
        };
        let id = match self.launch(claim, &keys, &group, &image) {
            Ok(Created::Id(id)) => id,
            Ok(refused) => {
                forget(claim);
                return Ok(refused);
            }
            // This xt won't connect to an instance whose launch it can't confirm.
            Err(e) => {
                forget(claim);
                return Err(e);
            }
        };
        // No instance may run without its provider guard.
        if let Err(e) = self.guard(claim, &id) {
            let why = format!("its expiry schedule couldn't be created ({e:#})");
            eprintln!("xt: EC2 instance {id} {why}, terminating it");
            if let Ok(mut failed) = keys.failed.lock() {
                *failed = Some(why);
            }
            if let Err(e) = self.terminate(&id) {
                eprintln!("xt: terminating {id} is still pending: {e:#}");
            }
        }
        Ok(Created::Id(id))
    }

    fn inspect(&self, claim: &Claim, connect: bool) -> Result<Status> {
        let found = self.instance(claim)?;
        let schedule = self.schedule(claim)?;
        let Some(instance) = found else {
            // RunInstances is sent once, and its ClientToken makes any replay
            // return the same instance. So once EC2 has had time to show it,
            // past the claim's expiry, nothing can appear later.
            if time::now_s() < claim.expires_at + SETTLE {
                return Ok(Status::Pending);
            }
            if schedule.is_some() {
                self.unguard(claim)?;
            }
            return Ok(Status::Absent(claim.bound()?));
        };
        if let Some(s) = &schedule {
            ensure!(s.instance.as_deref() == Some(instance.id.as_str()), "expiry schedule terminates another instance");
        }
        if instance.gone() {
            // Termination has begun and can't be undone: the guard is done.
            if schedule.is_some() {
                self.unguard(claim)?;
            }
            if instance.state == "terminated" {
                return Ok(Status::Absent(charge(claim.bound()?, &instance)?));
            }
        } else if schedule.is_none() {
            // Launched but never guarded: the creating xt stopped in between.
            eprintln!("xt: EC2 instance {} had no expiry schedule, adding it", instance.id);
            self.guard(claim, &instance.id)?;
        }
        if connect {
            return self.endpoint(claim, &instance);
        }
        Ok(Status::Present(instance.id, Fields::none()))
    }

    fn release(&self, _: &State, claim: &Claim) -> Result<u64> {
        // Nothing connects after a release starts. The login key's directory
        // goes when the last connection using it closes.
        forget(claim);
        let id = match self.inspect(claim, false)? {
            Status::Absent(seconds) => return Ok(seconds),
            Status::Present(id, _) => id,
            // Not shown yet, or no longer: terminating by id is still safe.
            Status::Pending => claim.id.clone().context("machine identity is unconfirmed")?,
        };
        ensure!(claim.id.as_deref() == Some(id.as_str()), "missing immutable machine id");
        self.terminate(&id)?;
        let end = Instant::now() + TERMINATION;
        let mut delay = Duration::from_millis(200);
        loop {
            if let Status::Absent(seconds) = self.inspect(claim, false)? {
                return Ok(seconds);
            }
            ensure!(Instant::now() + delay < end, "EC2 is still terminating {id}, check xt reconcile later");
            if self.call.interruptible {
                proc::sleep(delay, self.call.deadline.map(|d| d.min(end)))?;
            } else {
                std::thread::sleep(delay);
            }
            delay = (delay * 2).min(Duration::from_secs(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_aws_formats() {
        assert!(region("us-east-1") && region("ap-southeast-2") && region("il-central-1"));
        assert!(!region("cn-north-1") && !region("us-gov-west-1") && !region("us-east") && !region("US-east-1"));
        assert!(instance_type("t3.micro") && instance_type("c7g.large") && instance_type("m7i-flex.large"));
        assert!(!instance_type("t3") && !instance_type("t3.micro;x") && !instance_type(".large"));
        assert!(instance_id("i-1234567890abcdef0") && instance_id("i-12345678"));
        assert!(!instance_id("i-1234567890ABCDEF0") && !instance_id("i-123") && !instance_id("sg-12345678"));
        assert!(image_id("ami-0123456789abcdef0") && !image_id("ami-xyz"));
        assert!(role_arn("arn:aws:iam::123456789012:role/crosstown-scheduler"));
        assert!(role_arn("arn:aws:iam::123456789012:role/service/crosstown"));
        assert!(!role_arn("arn:aws:iam::12345:role/x") && !role_arn("arn:aws:iam::123456789012:user/x"));
        assert!(!role_arn("arn:aws-cn:iam::123456789012:role/x"));
        assert_eq!(code(" AuthFailure "), Some("AuthFailure"));
        assert_eq!(code("InvalidInstanceID.NotFound"), Some("InvalidInstanceID.NotFound"));
        assert!(code("<script>").is_none() && code("").is_none());
    }

    #[test]
    fn only_capacity_and_limits_move_to_the_next_offer() {
        for (c, retry) in [
            ("InsufficientInstanceCapacity", 60),
            ("InstanceLimitExceeded", 600),
            ("VcpuLimitExceeded", 600),
            ("RequestLimitExceeded", 60),
        ] {
            let r = refusal(c).unwrap();
            assert!(r.capacity && !r.everywhere && r.reason.contains(c));
            assert_eq!(r.retry_after, retry);
        }
        assert!(refusal("AuthFailure").is_none() && refusal("IdempotentParameterMismatch").is_none());
    }

    const DESCRIBE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<DescribeInstancesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <requestId>8f7724cf-496f-496e-8fe3-example</requestId>
  <reservationSet>
    <item>
      <reservationId>r-1234567890abcdef0</reservationId>
      <instancesSet>
        <item>
          <instanceId>i-1234567890abcdef0</instanceId>
          <instanceState><code>48</code><name>terminated</name></instanceState>
          <reason>User initiated (2026-12-17 10:05:30 GMT)</reason>
          <instanceType>t3.micro</instanceType>
          <launchTime>2026-12-17T10:00:00.000Z</launchTime>
          <ipAddress>54.194.252.215</ipAddress>
          <clientToken>xt-00000000000000000000000000000001</clientToken>
          <tagSet><item><key>Name</key><value>xt-00000000000000000000000000000001</value></item>
            <item><key>crosstown:lease</key><value>a &amp; b</value></item></tagSet>
        </item>
      </instancesSet>
    </item>
  </reservationSet>
</DescribeInstancesResponse>"#;

    #[test]
    fn reads_ec2_replies_and_errors() {
        let doc = Node::parse(DESCRIBE.as_bytes()).unwrap();
        assert_eq!(doc.name, "DescribeInstancesResponse");
        let item = doc.items("reservationSet").next().unwrap().items("instancesSet").next().unwrap();
        let i = Instance::read(item).unwrap();
        assert_eq!(i.id, "i-1234567890abcdef0");
        assert_eq!(i.state, "terminated");
        assert_eq!(i.address.as_deref(), Some("54.194.252.215"));
        assert_eq!(i.tags["crosstown:lease"], "a & b");
        assert_eq!(i.token, "xt-00000000000000000000000000000001");
        let error = br#"<?xml version="1.0" encoding="UTF-8"?>
<Response><Errors><Error><Code>InsufficientInstanceCapacity</Code><Message>key AKIA...</Message></Error></Errors><RequestID>ea966190</RequestID></Response>"#;
        let raw = Raw { status: 500, body: error.to_vec(), error_type: None };
        assert!(matches!(answer(&raw).unwrap(), Answer::Error(500, c) if c == "InsufficientInstanceCapacity"));
        let raw = Raw { status: 502, body: b"<html>bad gateway</html>".to_vec(), error_type: None };
        assert!(matches!(answer(&raw).unwrap(), Answer::Other(502)));
        assert!(Node::parse(b"<!DOCTYPE x [<!ENTITY a 'b'>]><x>&a;</x>").is_err());
        assert!(Node::parse(b"<a></a><b></b>").is_err());
    }

    #[test]
    fn parser_trial_ec2_reply() {
        crate::parser_trials::exercise(DESCRIBE.as_bytes(), |xml| {
            let Ok(doc) = Node::parse(xml) else { return false };
            doc.items("reservationSet")
                .flat_map(|r| r.items("instancesSet"))
                .map(|item| Instance::read(item).is_ok())
                .last()
                .unwrap_or(false)
        });
    }

    fn instance(launched: &str, reason: &str) -> Instance {
        Instance {
            id: "i-1234567890abcdef0".into(),
            state: "terminated".into(),
            token: String::new(),
            launched: crate::http::parse_time(launched),
            reason: reason.into(),
            address: None,
            tags: BTreeMap::new(),
        }
    }

    #[test]
    fn charges_launch_to_termination_with_a_minute_minimum() {
        let i = instance("2026-12-17T10:00:00.000Z", "User initiated (2026-12-17 10:05:30 GMT)");
        assert_eq!(charge(600, &i).unwrap(), 330);
        let i = instance("2026-12-17T10:00:00.000Z", "User initiated (2026-12-17 10:00:12 GMT)");
        assert_eq!(charge(600, &i).unwrap(), 60);
        // No readable termination time: the whole reservation.
        assert_eq!(charge(600, &instance("2026-12-17T10:00:00.000Z", "")).unwrap(), 600);
        assert_eq!(charge(600, &instance("2026-12-17T10:00:00.000Z", "Server.SpotInstanceTermination")).unwrap(), 600);
        assert_eq!(charge(600, &instance("garbage", "User initiated (2026-12-17 10:05:30 GMT)")).unwrap(), 600);
        // Up to the guard's minute past the expiry is the reservation.
        let i = instance("2026-12-17T10:00:00.000Z", "User initiated (2026-12-17 10:10:59 GMT)");
        assert_eq!(charge(600, &i).unwrap(), 600);
        let i = instance("2026-12-17T10:00:00.000Z", "User initiated (2026-12-17 11:00:00 GMT)");
        assert!(charge(600, &i).unwrap_err().to_string().contains("check it before settling"));
        assert_eq!(ended("User initiated (2026-12-17 10:05:30 GMT)"), crate::http::parse_time("2026-12-17T10:05:30Z"));
        assert!(ended("User initiated (2026-12-17T10:05:30 GMT)").is_none());
    }

    #[test]
    fn credentials_come_from_a_login_or_a_static_profile() {
        let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        assert!(login_keys(&format!("AKIAIOSFODNN7EXAMPLE:{secret}")).is_ok());
        assert!(login_keys(&format!("AKIAIOSFODNN7EXAMPLE:{secret}:{}", "A".repeat(40))).is_ok());
        let err = login_keys(secret).err().unwrap().to_string();
        assert!(!err.contains(secret));
        let file = format!(
            "[default]\naws_access_key_id = AKIAIOSFODNN7EXAMPLE\naws_secret_access_key = {secret}\n\n\
             [sso]\nsso_session = corp\n[proc]\ncredential_process = /bin/echo\naws_access_key_id=AKIAIOSFODNN7EXAMPLE\n"
        );
        assert!(profile_keys(&file, "default").is_ok());
        let err = profile_keys(&file, "proc").err().unwrap().to_string();
        assert!(err.contains("credential_process") && !err.contains("/bin/echo"));
        assert!(profile_keys(&file, "sso").err().unwrap().to_string().contains("sso_session"));
        assert!(profile_keys(&file, "missing").err().unwrap().to_string().contains("isn't in"));
    }

    #[test]
    fn user_data_holds_the_keys_and_the_machine_guard() {
        let claim: Claim = serde_json::from_value(json!({
            "name":"xt-00000000000000000000000000000001","lease":"run","started":1000,"expires_at":1600,"id":null
        }))
        .unwrap();
        let keys = keys_for(&claim).unwrap();
        let text = user_data(&claim, &keys);
        assert!(text.starts_with("#cloud-config\n"));
        assert!(text.contains(&format!("      - {}\n", keys.login.public.trim())));
        assert!(text.contains(&format!("  ed25519_public: {}\n", keys.host)));
        assert!(text.contains("    -----BEGIN OPENSSH PRIVATE KEY-----\n"));
        assert!(text.contains("end=1600;") && text.contains("poweroff") && text.contains("--uid-owner 0"));
        assert!(!text.contains("sudo"));
        assert_eq!(keys.host.split(' ').count(), 2);
        assert!(Arc::ptr_eq(&keys, &keys_for(&claim).unwrap()));
        forget(&claim);
        assert!(held(&claim).is_none());
        assert_eq!(
            description("Crosstown account=team lease=run instance=i-12345678"),
            (Some("team".into()), Some("run".into()), Some("i-12345678".into()))
        );
        let target = json!({"Arn": TERMINATE, "Input": "{\"InstanceIds\":[\"i-12345678\"]}"});
        assert_eq!(target_instance(&target).as_deref(), Some("i-12345678"));
        assert!(
            target_instance(&json!({"Arn": TERMINATE, "Input": "{\"InstanceIds\":[\"i-12345678\",\"i-87654321\"]}"}))
                .is_none()
        );
    }
}
