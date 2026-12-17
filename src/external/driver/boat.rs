//! boat.dev sandboxes through boat's own API, with the member's API key.
//! The key goes only to boat's origin, never to a log, record, SSH client
//! or the workload. Every reply is checked against the claim's name, lease
//! and account labels before it counts as evidence.
use super::{Call, Created, Driver, Listed, Refusal};
use crate::{
    external::{
        Claim, Spec,
        endpoint::{Fields, Identity},
        identifier,
        io::Status,
    },
    http::{Api, Method, Reply},
    proc,
    state::{State, ci::Event},
    time,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::{
    cell::OnceCell,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) const API: &str = "https://boat.dev/api/v1";
/// Every documented state, so a sweep also finds archived sandboxes.
const STATES: &str = "init,provisioning,provisioned,cloning,ready,idle,running,archiving,archived,error,cancelled";
const LEASE: &str = "crosstown/lease";
const ACCOUNT: &str = "crosstown/account";
const MAX_TTL: u64 = 2_592_000;
/// boat's sizes and their price against the default size, which Crosstown
/// counts as one included minute per minute.
pub(crate) const SIZES: [(&str, f64); 4] = [("small", 0.5), ("default", 1.0), ("large", 2.0), ("xlarge", 0.2 / 0.036)];
/// A deletion that boat hasn't finished by then stays open for reconcile.
const DELETION: Duration = Duration::from_secs(60);

pub(crate) fn rate(size: &str) -> Option<f64> {
    SIZES.iter().find(|(name, _)| *name == size).map(|(_, rate)| *rate)
}

pub(super) fn validate(t: &crate::config::Target, spec: &Spec) -> Result<()> {
    for offer in std::iter::once(&t.offer).chain(&t.fallback_offers) {
        ensure!(offer.keys().all(|k| k == "size"), "boat offers take only size");
        if let Some(size) = offer.get("size") {
            ensure!(rate(size).is_some(), "boat size is small, default, large or xlarge");
        }
    }
    ensure!(t.os.as_deref().is_none_or(|os| os == "linux"), "boat sandboxes run Linux");
    ensure!(t.user.is_none(), "boat names the SSH user for each sandbox, leave user unset");
    if let Some(url) = &spec.api_url {
        ensure!(url == API || super::loopback(url), "boat api_url must be {API} or a loopback fixture");
    }
    Ok(())
}

fn sandbox_id(s: &str) -> bool {
    s.strip_prefix("bx_")
        .is_some_and(|rest| rest.len() == 8 && rest.bytes().all(|b| b"23456789abcdefghjkmnpqrstuvwxyz".contains(&b)))
}

fn operation_id(s: &str) -> bool {
    s.strip_prefix("bdop_").is_some_and(|rest| rest.len() == 32 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A provider code safe to show: boat's own error envelope only.
fn code(v: &Value) -> Option<&str> {
    if v.get("ok") != Some(&Value::Bool(false)) {
        return None;
    }
    v.pointer("/error/code")
        .or_else(|| v.get("code"))
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty() && c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

/// A start boat declined. boat never queues a start, so its own error
/// envelope with one of these codes is evidence that nothing was created.
fn refusal(reply: &Reply) -> Option<Refusal> {
    let v = &reply.body;
    let code = code(v)?;
    let hint = |key: &str| v.get(key).or_else(|| v.pointer(&format!("/error/details/{key}"))).and_then(Value::as_u64);
    let (capacity, everywhere, fallback, text) = match (reply.status, code) {
        (429, "rate_limited") => (true, true, 60, "boat's start rate limit"),
        (429, "limit_reached") => (true, true, 30, "boat's concurrent sandbox limit"),
        (429, "member_limit_reached") => (true, true, 30, "the member's sandbox limit"),
        (429, "IP_RATE_LIMIT_EXCEEDED") => (true, true, 60, "boat's per-address rate limit"),
        (503, "no_ready_machine") => (true, false, 5, "boat has no ready machine at this size"),
        (503, "service_unavailable") => (true, true, 120, "boat is unavailable"),
        (402, _) => (false, true, 600, "this boat account needs a paid plan before it can start sandboxes"),
        _ => return None,
    };
    let retry_after = reply.retry_after.or_else(|| hint("retryAfterSeconds")).or_else(|| hint("retryAfter"));
    Some(Refusal {
        reason: format!("{text} ({code})"),
        capacity,
        everywhere,
        retry_after: retry_after.unwrap_or(fallback),
    })
}

/// Keep only the key type and data, as the pinned transport requires.
fn host_key(raw: &str) -> Result<String> {
    let mut words = raw.split_ascii_whitespace();
    let (Some(kind), Some(data)) = (words.next(), words.next()) else { bail!("invalid boat host key") };
    Ok(format!("{kind} {data}"))
}

pub(super) struct Boat<'a> {
    call: Call<'a>,
    api: Api,
    /// This lease's SSH login key, made at the first registration.
    login: OnceCell<Arc<Identity>>,
}

impl<'a> Boat<'a> {
    pub(super) fn new(call: Call<'a>) -> Result<Self> {
        let var = &call.spec.env[0];
        let token = crate::login::profile::adapter_secret(call.target, var, call.deadline, call.interruptible)?;
        ensure!(
            token.starts_with("boat_") && token.len() <= 512 && token.bytes().all(|b| b.is_ascii_graphic()),
            "the boat API key in {var} must be one boat_ key"
        );
        let base = call.spec.api_url.as_deref().unwrap_or(API);
        let api = Api::boat(base, crate::credential::Bearer::fixed(token.to_string()));
        if !call.interruptible {
            api.for_cleanup();
        }
        Ok(Self { call, api, login: OnceCell::new() })
    }

    fn account(&self) -> &str {
        &self.call.spec.account
    }

    fn send(&self, method: Method, path: &str, body: Option<&Value>, headers: &[(&str, &str)]) -> Result<Reply> {
        self.api.set_deadline(Some(self.call.limit()));
        let own: Vec<(String, String)> = headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        self.api.request(method, path, body, &own)
    }

    fn unauthorized(&self) -> anyhow::Error {
        let how = match &self.call.target.login {
            Some(login) => format!("xt login {} --token-stdin", login.provider),
            None => format!("a new key in {}", self.call.spec.env[0]),
        };
        anyhow!("boat rejected the API key (401 unauthorized). Store a current key with sandbox access using `{how}`")
    }

    fn failure(&self, what: &str, reply: &Reply) -> anyhow::Error {
        if reply.status == 401 {
            return self.unauthorized();
        }
        if reply.status == 403 {
            return anyhow!("boat refused {what} (403 forbidden). Use an API key with full sandbox access");
        }
        anyhow!("boat answered {} ({}) to {what}", reply.status, code(&reply.body).unwrap_or("no error code"))
    }

    /// Never act on a sandbox without this lease's name and account labels.
    fn check(&self, sb: &Value, claim: &Claim) -> Result<String> {
        let id = sb["id"].as_str().filter(|s| sandbox_id(s)).context("invalid boat sandbox id")?;
        ensure!(claim.id.as_deref().is_none_or(|known| known == id), "provider machine id changed");
        ensure!(
            sb["name"] == claim.name.as_str()
                && sb["labels"][LEASE] == claim.lease.as_str()
                && sb["labels"][ACCOUNT] == self.account(),
            "provider machine id, account or lease changed"
        );
        Ok(id.to_owned())
    }

    fn sandboxes(&self, filters: &[(&str, &str)]) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..1000 {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in filters {
                query.append_pair(k, v);
            }
            query.append_pair("state", STATES).append_pair("limit", "200");
            if let Some(c) = &cursor {
                query.append_pair("cursor", c);
            }
            let reply = self.send(Method::Get, &format!("/sandboxes?{}", query.finish()), None, &[])?;
            if reply.status != 200 {
                return Err(self.failure("a sandbox listing", &reply));
            }
            let v = &reply.body;
            ensure!(v["ok"] == true && v["type"] == "sandbox.list", "unconfirmed boat sandbox listing");
            out.extend(v["sandboxes"].as_array().context("missing boat sandbox list")?.iter().cloned());
            // A listing that can't say whether it is complete proves nothing.
            match v["pageInfo"]["hasMore"].as_bool().context("boat listing omitted pageInfo.hasMore")? {
                false => return Ok(out),
                true => {
                    let next = v["pageInfo"]["nextCursor"]
                        .as_str()
                        .filter(|c| !c.is_empty() && c.len() <= 1024 && Some(*c) != cursor.as_deref())
                        .context("boat listing has more pages but no new cursor")?;
                    cursor = Some(next.to_owned());
                }
            }
        }
        bail!("boat listing has too many pages")
    }

    fn login_key(&self) -> Result<Arc<Identity>> {
        if let Some(key) = self.login.get() {
            return Ok(key.clone());
        }
        let key = Arc::new(Identity::new()?);
        Ok(self.login.get_or_init(|| key).clone())
    }

    /// Register this lease's public key and read the endpoint boat vouches
    /// for. Each call registers again, so a host key or address that changed
    /// between two inspections shows up as a changed endpoint.
    fn register(&self, id: &str, sb: &Value) -> Result<Status> {
        let key = self.login_key()?;
        let body = json!({"key": key.public});
        let reply = self.send(Method::Post, &format!("/sandboxes/{id}/sshkey"), Some(&body), &[])?;
        match reply.status {
            200 | 201 => {}
            // SSH works only while the sandbox runs. Keep waiting.
            409 => return Ok(Status::Present(id.to_owned(), Fields::none())),
            _ => return Err(self.failure("an SSH key registration", &reply)),
        }
        let v = &reply.body;
        ensure!(
            v["ok"] == true && v["type"] == "ssh_key.configured" && v["success"] == true,
            "unconfirmed boat SSH key registration"
        );
        let user = v["sshUser"].as_str().filter(|u| identifier(u) && u.len() <= 64).context("invalid boat SSH user")?;
        let ip = v["machineIp"].as_str().context("missing boat machine address")?;
        let (address, port) = match &v["sshEndpoint"] {
            Value::Null => (ip, 22),
            Value::String(endpoint) => {
                let (host, port) = endpoint.rsplit_once(':').context("invalid boat SSH endpoint")?;
                let port = port.parse::<u16>().ok().filter(|p| *p > 0).context("invalid boat SSH port")?;
                (host.trim_start_matches('[').trim_end_matches(']'), port)
            }
            _ => bail!("invalid boat SSH endpoint"),
        };
        // The sandbox and the registration must describe the same machine.
        for (field, value) in [("ip", Some(ip)), ("sshEndpoint", v["sshEndpoint"].as_str())] {
            if let Some(listed) = sb[field].as_str() {
                ensure!(Some(listed) == value, "boat sandbox address changed during SSH registration");
            }
        }
        let keys = vec![host_key(v["hostKey"].as_str().context("missing boat host key")?)?];
        Ok(Status::Present(id.to_owned(), Fields::provided(address, port, keys, user, key)))
    }

    fn state(&self, claim: &Claim, id: &str, sb: &Value, connect: bool) -> Result<Status> {
        ensure!(sb["id"] == id, "provider machine id changed");
        let state = sb["state"].as_str().context("missing boat sandbox state")?;
        if state == "cancelled" {
            // boat couldn't get a machine for this create, so nothing ran.
            // It reports only the id and state, once, then answers 404.
            return Ok(Status::Absent(self.charge(claim, id)?));
        }
        self.check(sb, claim)?;
        match state {
            "init" | "provisioning" | "provisioned" | "cloning" => Ok(Status::Present(id.to_owned(), Fields::none())),
            "ready" | "idle" | "running" if connect => self.register(id, sb),
            "ready" | "idle" | "running" | "archiving" | "archived" if !connect => {
                Ok(Status::Present(id.to_owned(), Fields::none()))
            }
            "archiving" | "archived" => bail!("boat sandbox {id} was archived before it was ready"),
            "error" if connect => bail!("boat sandbox {id} failed to start (error state)"),
            "error" => {
                eprintln!("xt: boat sandbox {id} reports an error, deleting it anyway");
                Ok(Status::Present(id.to_owned(), Fields::none()))
            }
            _ => bail!("unknown boat sandbox state"),
        }
    }

    /// A lost create reply: look the claim up by its name and labels.
    fn find(&self, claim: &Claim, connect: bool) -> Result<Status> {
        let lease = format!("{LEASE}={}", claim.lease);
        let account = format!("{ACCOUNT}={}", self.account());
        let found = self.sandboxes(&[("name", &claim.name), ("label", &lease), ("label", &account)])?;
        let mut matches = found.iter().filter(|sb| sb["name"] == claim.name.as_str());
        match (matches.next(), matches.next()) {
            (Some(sb), None) => {
                let id = self.check(sb, claim)?;
                self.state(claim, &id, sb, connect)
            }
            (Some(_), Some(_)) => bail!("boat lists two sandboxes for one claim"),
            // boat never queues a start, so a create still in flight finishes
            // long before the claim's expiry. Crosstown never sends a create
            // again, so the 24-hour idempotency window can't make one later.
            // Until the expiry passes, absence from the listing proves nothing.
            (None, _) if time::now_s() >= claim.expires_at => Ok(Status::Absent(claim.bound()?)),
            (None, _) => Ok(Status::Pending),
        }
    }

    /// True once the tracked deletion finished.
    fn deleted(&self, op: &str, id: &str) -> Result<bool> {
        ensure!(operation_id(op), "invalid boat deletion operation");
        let reply = self.send(Method::Get, &format!("/deletion-operations/{op}"), None, &[])?;
        if reply.status != 200 {
            return Err(self.failure("a deletion check", &reply));
        }
        let status = self.operation(&reply.body, id)?.1;
        Ok(status == "completed")
    }

    fn operation<'v>(&self, v: &'v Value, id: &str) -> Result<(String, &'v str)> {
        ensure!(
            v["ok"] == true && matches!(v["type"].as_str(), Some("deletion.operation" | "sandbox.deleting")),
            "unconfirmed boat deletion"
        );
        let op = &v["operation"];
        let op_id = op["id"].as_str().filter(|s| operation_id(s)).context("invalid boat deletion operation")?;
        ensure!(op["targetId"] == id, "boat deletion names another sandbox");
        let status = op["status"].as_str().context("missing boat deletion status")?;
        ensure!(matches!(status, "pending" | "processing" | "blocked" | "completed"), "unknown boat deletion status");
        Ok((op_id.to_owned(), status))
    }

    /// Wall-clock seconds from boat's billable usage, which already includes
    /// the size's multiplier. None when boat has no usage to give.
    fn usage(&self, id: &str) -> Result<Option<(u64, bool)>> {
        let reply = self.send(Method::Get, &format!("/sandboxes/{id}/usage"), None, &[])?;
        let v = &reply.body;
        if reply.status != 200 || v["ok"] != true || v["type"] != "sandbox.usage" || v["sandboxId"] != id {
            return Ok(None);
        }
        let seconds = v["seconds"].as_f64().filter(|s| s.is_finite() && *s >= 0.0);
        let multiplier = v["billingMultiplier"].as_f64().filter(|m| m.is_finite() && *m > 0.0);
        let (Some(seconds), Some(multiplier)) = (seconds, multiplier) else { return Ok(None) };
        let wall = (seconds / multiplier).ceil();
        ensure!(wall < 1e12, "invalid boat usage");
        Ok(Some((wall as u64, v["running"] == true)))
    }

    fn charge(&self, claim: &Claim, id: &str) -> Result<u64> {
        let bound = claim.bound()?;
        match self.usage(id)? {
            Some((seconds, _)) => {
                ensure!(
                    seconds <= bound,
                    "boat billed sandbox {id} beyond its reserved lifetime, check before settling"
                );
                Ok(seconds)
            }
            // Missing usage costs the whole reservation (rule 3.9), even when
            // boat reports the sandbox cancelled: boat bills from create.
            None => Ok(bound),
        }
    }

    fn wait_deleted(&self, op: &str, id: &str) -> Result<()> {
        let end = Instant::now() + DELETION;
        let mut delay = Duration::from_millis(200);
        while !self.deleted(op, id)? {
            ensure!(Instant::now() + delay < end, "boat deletion of {id} still running, check xt reconcile later");
            if self.call.interruptible {
                proc::sleep(delay, self.call.deadline.map(|d| d.min(end)))?;
            } else {
                std::thread::sleep(delay);
            }
            delay = (delay * 2).min(Duration::from_secs(2));
        }
        Ok(())
    }
}

impl Driver for Boat<'_> {
    fn list(&self) -> Result<Vec<Listed>> {
        let account = format!("{ACCOUNT}={}", self.account());
        let mut machines = Vec::new();
        for sb in self.sandboxes(&[("label", &account)])? {
            let id = sb["id"].as_str().filter(|s| sandbox_id(s)).context("invalid boat sandbox id")?;
            let label = |key: &str| sb["labels"][key].as_str().map(str::to_owned);
            machines.push(Listed {
                name: sb["name"].as_str().unwrap_or_default().to_owned(),
                id: id.to_owned(),
                lease: label(LEASE),
                account: label(ACCOUNT),
            });
        }
        Ok(machines)
    }

    fn create(&self, claim: &Claim) -> Result<Created> {
        let now = time::now_s();
        ensure!(claim.expires_at > now, "provider lease expired before creation");
        // boat archives the sandbox when this runs out, even if xt is gone.
        let ttl = (claim.expires_at - now).clamp(1, MAX_TTL);
        let mut body = json!({
            "name": claim.name,
            "ttlSeconds": ttl,
            "labels": {LEASE: claim.lease, ACCOUNT: self.account()},
        });
        if let Some(size) = self.call.offer.get("size") {
            body["type"] = size.as_str().into();
        }
        let reply = self.send(Method::Post, "/sandboxes", Some(&body), &[("Idempotency-Key", &claim.name)])?;
        if matches!(reply.status, 200..=202) {
            let v = &reply.body;
            ensure!(v["ok"] == true && v["type"] == "sandbox.created", "unconfirmed boat create response");
            return Ok(Created::Id(self.check(&v["sandbox"], claim)?));
        }
        if let Some(refused) = refusal(&reply) {
            return Ok(Created::Refused(refused));
        }
        // boat's own envelope rejecting the request also proves nothing
        // started. Anything else may have created a sandbox.
        if matches!(reply.status, 400 | 401 | 403) && code(&reply.body).is_some() {
            let reason = self.failure("the sandbox request", &reply).to_string();
            return Ok(Created::Refused(Refusal { reason, capacity: false, everywhere: false, retry_after: 0 }));
        }
        Err(self.failure("a sandbox create, which may have started one", &reply))
    }

    fn inspect(&self, claim: &Claim, connect: bool) -> Result<Status> {
        let Some(id) = &claim.id else { return self.find(claim, connect) };
        ensure!(sandbox_id(id), "invalid boat sandbox id");
        let reply = self.send(Method::Get, &format!("/sandboxes/{id}"), None, &[])?;
        match reply.status {
            200 => {
                let v = &reply.body;
                ensure!(v["ok"] == true && v["type"] == "sandbox.info", "unconfirmed boat sandbox state");
                self.state(claim, id, &v["sandbox"], connect)
            }
            // A 404 proves nothing until the deletion it follows has finished,
            // or until the claim's expiry, when boat would only have archived
            // it. boat never reuses an id, so it can't come back.
            404 => match &claim.deletion {
                Some(op) if self.deleted(op, id)? => Ok(Status::Absent(self.charge(claim, id)?)),
                _ if time::now_s() >= claim.expires_at => Ok(Status::Absent(self.charge(claim, id)?)),
                _ => Ok(Status::Pending),
            },
            _ => Err(self.failure("a sandbox inspection", &reply)),
        }
    }

    fn release(&self, state: &State, claim: &Claim) -> Result<u64> {
        let id = match self.inspect(claim, false)? {
            Status::Absent(seconds) => return Ok(seconds),
            Status::Present(id, _) => id,
            // Gone from boat without a finished deletion on record: ask again.
            Status::Pending => claim.id.clone().context("machine identity is unconfirmed")?,
        };
        ensure!(claim.id.as_deref() == Some(id.as_str()), "missing immutable machine id");
        let mut known = claim.clone();
        let reply = self.send(Method::Delete, &format!("/sandboxes/{id}"), None, &[("X-Ascii-Confirm-Delete", &id)])?;
        match reply.status {
            200 | 202 => {
                let (op, _) = self.operation(&reply.body, &id)?;
                if known.deletion.as_deref() != Some(op.as_str()) {
                    state.record_ci(&claim.lease, Event::MachineDeleting(&op))?;
                    known.deletion = Some(op);
                }
            }
            404 if known.deletion.is_none() => {
                // An earlier delete whose reply was lost may have finished.
                // boat keeps usage for 30 days after deletion: only a usage
                // record that says the sandbox isn't running counts.
                return match self.usage(&id)? {
                    Some((seconds, false)) if seconds <= claim.bound()? => Ok(seconds),
                    _ => bail!("boat no longer lists sandbox {id} but hasn't confirmed its deletion"),
                };
            }
            404 => {}
            409 => bail!("boat refused to delete {id} (409): the confirmation header didn't match"),
            _ => return Err(self.failure("a deletion", &reply)),
        }
        let op = known.deletion.clone().context("missing boat deletion")?;
        self.wait_deleted(&op, &id)?;
        match self.inspect(&known, false)? {
            Status::Absent(seconds) => Ok(seconds),
            _ => bail!("boat finished deleting {id} but still lists it"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(status: u16, body: Value, retry_after: Option<u64>) -> Reply {
        Reply { status, body, retry_after }
    }

    #[test]
    fn only_boats_own_refusals_count_and_retry_after_is_kept() {
        let envelope = |code: &str| json!({"ok":false,"type":"sandbox.error","code":code,"error":{"code":code}});
        let r = refusal(&reply(429, envelope("rate_limited"), Some(42))).unwrap();
        assert!(r.capacity && r.everywhere);
        assert_eq!(r.retry_after, 42);
        let mut body = envelope("no_ready_machine");
        body["retryAfterSeconds"] = 5.into();
        let r = refusal(&reply(503, body, None)).unwrap();
        assert!(r.capacity && !r.everywhere);
        assert_eq!(r.retry_after, 5);
        let r = refusal(&reply(402, envelope("billing_required"), None)).unwrap();
        assert!(!r.capacity && r.reason.contains("paid plan"));
        // A proxy's 503 or an unknown code is not evidence that nothing started.
        assert!(refusal(&reply(503, json!({"message":"bad gateway"}), None)).is_none());
        assert!(refusal(&reply(429, envelope("something_new"), None)).is_none());
        assert!(refusal(&reply(503, envelope("<script>"), None)).is_none());
    }

    #[test]
    fn identifiers_follow_boats_formats() {
        assert!(sandbox_id("bx_23456789"));
        assert!(!sandbox_id("bx_2345678"));
        assert!(!sandbox_id("bx_1234567i"));
        assert!(!sandbox_id("bx_../../x"));
        assert!(operation_id(&format!("bdop_{}", "0a".repeat(16))));
        assert!(!operation_id("bdop_1"));
        assert_eq!(host_key("ssh-ed25519 AAAA user@host").unwrap(), "ssh-ed25519 AAAA");
        assert!(host_key("ssh-ed25519").is_err());
    }

    #[test]
    fn api_is_boat_or_a_loopback_fixture() {
        let loopback = super::super::loopback;
        assert!(loopback("http://127.0.0.1:8080/api/v1"));
        assert!(!loopback("http://127.0.0.1/api/v1"));
        assert!(!loopback("https://127.0.0.1:8080/api/v1"));
        assert!(!loopback("http://example.com:8080/api/v1"));
        assert!(!loopback("http://user:pw@127.0.0.1:8080/api/v1"));
        assert_eq!(rate("large"), Some(2.0));
        assert!(rate("huge").is_none());
    }
}
