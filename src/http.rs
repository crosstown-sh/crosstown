//! A small JSON API client: retries, rate limits, and ETags so an unchanged
//! answer to a poll costs nothing against the rate limit. The credential goes
//! only to the API's own origin (and hosts the target names for downloads),
//! never along a redirect to anywhere else.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::Value;
use ureq::{Agent, http::Response};
use url::Url;

use crate::proc;

/// How a request proves who sends it: a fixed header, or a signature over each request.
enum Auth {
    Header(String, String),
    Bearer(crate::credential::Bearer),
    Sign(std::sync::Arc<crate::kind::oci_sign::Signer>),
    /// AWS Signature Version 4 over the exact headers and bytes sent.
    Aws(std::sync::Arc<crate::sigv4::Signer>),
    /// Nothing to prove, for a public answer such as the caller's address.
    Anonymous,
}

/// What a request carries: nothing, a JSON value, or bytes of a stated type.
#[derive(Clone, Copy)]
enum Payload<'a> {
    Empty,
    Json(&'a Value),
    Bytes(&'a str, &'a [u8]),
}

impl<'a> Payload<'a> {
    fn json(body: Option<&'a Value>) -> Self {
        body.map_or(Self::Empty, Self::Json)
    }
}

pub struct Api {
    agent: Agent,
    base: String,
    auth: Auth,
    extra: Vec<(String, String)>,
    service: &'static str,
    /// Other exact origins that may see the credential: the provider's own
    /// download host, and HTTPS hosts the target explicitly trusts.
    trusted: Vec<url::Origin>,
    /// Wait out a 429 on a write. Off for an API whose 429 is a refusal
    /// the caller acts on, such as trying the next offer.
    retry_limited_writes: bool,
    deadline: Mutex<Option<Instant>>,
    /// Off for cleanup after a stop: a cancel must still get through.
    interruptible: std::sync::atomic::AtomicBool,
    etags: Mutex<HashMap<String, (String, Value)>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

impl Method {
    fn name(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        }
    }
}

/// A whole answer, for an API whose refusals carry meaning in a header too.
pub struct Reply {
    pub status: u16,
    pub body: Value,
    /// Retry-After in seconds, when the API sent one.
    pub retry_after: Option<u64>,
}

/// An answer as bytes, for an API that isn't JSON or names its errors in a header.
pub struct Raw {
    pub status: u16,
    pub body: Vec<u8>,
    /// AWS's x-amzn-ErrorType, without the namespace after a colon.
    pub error_type: Option<String>,
}

fn agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(120)))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .user_agent("crosstown")
        .build()
        .into()
}

// Parse, compare and send the same normalized URL. Reject embedded credentials
// even on a trusted host, including when they came from a Location header.
fn checked(mut url: Url) -> Result<Url> {
    ensure!(matches!(url.scheme(), "http" | "https") && url.has_host(), "expected an HTTP URL");
    ensure!(url.username().is_empty() && url.password().is_none(), "credentials in HTTP URL");
    url.set_fragment(None);
    Ok(url)
}

fn resolve(base: &str, location: &str) -> Result<Url> {
    checked(Url::parse(base)?.join(location)?)
}

const CLEANUP: Duration = Duration::from_secs(15);

impl Api {
    pub fn github(base: &str, token: &str) -> Api {
        Self::github_bearer(base, crate::credential::Bearer::fixed(token.into()))
    }

    pub fn github_bearer(base: &str, token: crate::credential::Bearer) -> Api {
        Self::new(
            base,
            Auth::Bearer(token),
            vec![
                ("Accept".into(), "application/vnd.github+json".into()),
                ("X-GitHub-Api-Version".into(), "2022-11-28".into()),
            ],
            "GitHub",
            Vec::new(),
        )
    }

    pub fn circleci(base: &str, token: &str) -> Api {
        Self::new(
            base,
            Auth::Header("Circle-Token".into(), token.to_string()),
            vec![("Accept".into(), "application/json".into())],
            "CircleCI",
            Vec::new(),
        )
    }

    /// Oracle Cloud's API in one region: each request signed with the API key.
    pub fn oracle(base: &str, signer: std::sync::Arc<crate::kind::oci_sign::Signer>) -> Api {
        Self::new(base, Auth::Sign(signer), vec![("Accept".into(), "application/json".into())], "Oracle", Vec::new())
    }

    /// One AWS service in one region, each request signed with SigV4. A
    /// throttled write is the caller's to handle: a create is never resent.
    pub fn aws(base: &str, signer: crate::sigv4::Signer, service: &'static str) -> Api {
        let mut api = Self::new(base, Auth::Aws(std::sync::Arc::new(signer)), Vec::new(), service, Vec::new());
        api.retry_limited_writes = false;
        api
    }

    /// A public endpoint that needs no credential.
    pub fn anonymous(base: &str, service: &'static str) -> Api {
        Self::new(base, Auth::Anonymous, Vec::new(), service, Vec::new())
    }

    /// boat.dev's sandbox API. A 429 to a write is a refusal for the caller,
    /// never a wait: boat doesn't queue a start.
    pub fn boat(base: &str, token: crate::credential::Bearer) -> Api {
        let mut api = Self::new(
            base,
            Auth::Bearer(token),
            vec![("Accept".into(), "application/json".into())],
            "boat",
            Vec::new(),
        );
        api.retry_limited_writes = false;
        api
    }

    fn new(
        base: &str,
        auth: Auth,
        extra: Vec<(String, String)>,
        service: &'static str,
        trusted: Vec<url::Origin>,
    ) -> Api {
        Api {
            agent: agent(),
            base: base.trim_end_matches('/').to_string(),
            auth,
            extra,
            service,
            trusted,
            retry_limited_writes: true,
            deadline: Mutex::new(None),
            interruptible: std::sync::atomic::AtomicBool::new(true),
            etags: Mutex::new(HashMap::new()),
        }
    }

    // Nested cleanup operations share one budget. In particular, finding a
    // dispatched job and confirming its cancellation cannot each restart it.
    pub fn for_cleanup(&self) {
        if self.interruptible.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.set_deadline(Some(Instant::now() + CLEANUP));
        }
    }

    pub fn uninterrupted<T>(&self, f: impl FnOnce() -> T) -> T {
        let deadline = self.deadline();
        let was = self.interruptible.load(std::sync::atomic::Ordering::SeqCst);
        self.for_cleanup();
        let out = f();
        self.set_deadline(deadline);
        self.interruptible.store(was, std::sync::atomic::Ordering::SeqCst);
        out
    }

    pub fn pause(&self, wait: Duration) -> Result<()> {
        let deadline = self.deadline();
        if self.interruptible.load(std::sync::atomic::Ordering::SeqCst) {
            proc::sleep(wait, deadline)?;
        } else {
            std::thread::sleep(deadline.map_or(wait, |d| wait.min(d.saturating_duration_since(Instant::now()))));
            proc::check_wait(deadline, false)?;
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        proc::check_wait(self.deadline(), self.interruptible.load(std::sync::atomic::Ordering::SeqCst))?;
        Ok(())
    }

    // ureq enforces the network timeout, including while reading the body.
    // Also wake on signals while the OS is inside a blocking DNS or socket call.
    // Only the caller may retry or follow a redirect. A lost POST is reconciled.
    fn io<T: Send + 'static>(&self, f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
        use std::sync::mpsc::{RecvTimeoutError, sync_channel};
        self.check()?;
        let (send, recv) = sync_channel(1);
        std::thread::Builder::new().spawn(move || {
            let _ = send.send(f());
        })?;
        loop {
            let tick = Duration::from_millis(50);
            let wait = self.deadline().map_or(tick, |d| tick.min(d.saturating_duration_since(Instant::now())));
            let result = recv.recv_timeout(wait);
            self.check()?;
            match result {
                Ok(value) => return value,
                Err(RecvTimeoutError::Disconnected) => anyhow::bail!("HTTP worker stopped"),
                Err(RecvTimeoutError::Timeout) => (),
            }
        }
    }

    fn read(&self, mut resp: Response<ureq::Body>, limit: u64) -> Result<Vec<u8>> {
        self.io(move || Ok(resp.body_mut().with_config().limit(limit).read_to_vec()?))
    }

    /// Let these exact HTTPS hosts (default port) see the credential too.
    pub fn trust_hosts(&mut self, hosts: &[String]) {
        self.trusted.extend(hosts.iter().filter_map(|h| Url::parse(&format!("https://{h}/")).ok()).map(|u| u.origin()));
    }

    /// Let this exact origin (scheme, host and port) see the credential too.
    pub fn trust_origin(&mut self, url: &str) -> Result<()> {
        let url = checked(Url::parse(url).with_context(|| format!("{url:?} isn't a URL"))?)?;
        self.trusted.push(url.origin());
        Ok(())
    }

    /// Give up on retries (and stop waiting) at this instant.
    pub fn set_deadline(&self, deadline: Option<Instant>) {
        if let Ok(mut d) = self.deadline.lock() {
            *d = deadline;
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.deadline.lock().ok().and_then(|d| *d)
    }

    fn url(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            format!("{}{path}", self.base)
        }
    }

    /// May this URL see the credential?
    fn may_authenticate(&self, url: &str) -> bool {
        let (Ok(target), Ok(own)) = (Url::parse(url), Url::parse(&self.base)) else { return false };
        let origin = target.origin();
        origin == own.origin() || self.trusted.contains(&origin)
    }

    fn once(
        &self,
        method: Method,
        url: &str,
        body: Payload<'_>,
        etag: Option<&str>,
        auth: bool,
        own: &[(String, String)],
    ) -> Result<Response<ureq::Body>> {
        let (bytes, kind) = match body {
            Payload::Empty => (None, None),
            Payload::Json(v) => (Some(serde_json::to_vec(v).unwrap_or_default()), Some("application/json")),
            Payload::Bytes(kind, b) => (Some(b.to_vec()), Some(kind)),
        };
        // Everything sent besides the credential, so a signature can cover it.
        let mut plain: Vec<(String, String)> = self.extra.clone();
        // Per-request headers belong to the API's own origin, like the credential.
        if auth {
            plain.extend(own.iter().cloned());
        }
        if let Some(kind) = kind
            && !plain.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            plain.push(("Content-Type".into(), kind.into()));
        }
        let mut headers: Vec<(String, String)> = Vec::new();
        if auth {
            match &self.auth {
                Auth::Bearer(source) => {
                    let token =
                        source.get(self.deadline(), self.interruptible.load(std::sync::atomic::Ordering::SeqCst))?;
                    headers.push(("Authorization".into(), format!("Bearer {}", token.as_str())));
                }
                Auth::Header(k, v) => headers.push((k.clone(), v.clone())),
                Auth::Sign(s) => {
                    headers.extend(s.headers(method.name(), url, bytes.as_deref(), crate::time::now_s())?)
                }
                Auth::Aws(s) => headers.extend(s.headers(
                    method.name(),
                    url,
                    &plain,
                    bytes.as_deref().unwrap_or_default(),
                    crate::time::now_s(),
                )?),
                Auth::Anonymous => (),
            }
        }
        // Oracle's signature names its own content type.
        let typed = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
        headers.extend(plain.into_iter().filter(|(k, _)| !(typed && k.eq_ignore_ascii_case("content-type"))));
        self.check()?;
        let max = Duration::from_secs(120);
        let timeout = self.deadline().map_or(max, |d| max.min(d.saturating_duration_since(Instant::now())));
        match method {
            Method::Get => {
                let mut req = self.agent.get(url).config().timeout_global(Some(timeout)).build();
                for (k, v) in &headers {
                    req = req.header(k, v);
                }
                if let Some(tag) = etag {
                    req = req.header("If-None-Match", tag);
                }
                self.io(move || Ok(req.call()?))
            }
            Method::Delete => {
                let mut req = self.agent.delete(url).config().timeout_global(Some(timeout)).build();
                for (k, v) in &headers {
                    req = req.header(k, v);
                }
                self.io(move || Ok(req.call()?))
            }
            Method::Post | Method::Put => {
                let mut req = if method == Method::Put { self.agent.put(url) } else { self.agent.post(url) };
                for (k, v) in &headers {
                    req = req.header(k, v);
                }
                // As bytes, so a signature covers exactly what is sent.
                let req = req.config().timeout_global(Some(timeout)).build();
                self.io(move || Ok(req.send(bytes.as_deref().unwrap_or_default())?))
            }
        }
    }

    /// One request, following GET redirects by hand: the credential goes only
    /// where may_authenticate allows, so a hop to storage never carries it.
    fn follow(
        &self,
        method: Method,
        url: &str,
        body: Payload<'_>,
        etag: Option<&str>,
        own: &[(String, String)],
    ) -> Result<Response<ureq::Body>> {
        let mut url = checked(Url::parse(url)?)?;
        let mut auth = self.may_authenticate(url.as_str());
        for _ in 0..6 {
            let resp = self.once(method, url.as_str(), body, etag.filter(|_| auth), auth, own)?;
            let status = resp.status().as_u16();
            let location = resp.headers().get("location").and_then(|v| v.to_str().ok()).map(String::from);
            match (method, status, location) {
                (Method::Get, 301 | 302 | 303 | 307 | 308, Some(loc)) => {
                    let next = resolve(url.as_str(), &loc)?;
                    // Once a chain leaves the trusted hosts, no later hop can reattach the credential.
                    auth = auth && self.may_authenticate(next.as_str());
                    url = next;
                }
                _ => return Ok(resp),
            }
        }
        anyhow::bail!("too many HTTP redirects")
    }

    fn send(
        &self,
        method: Method,
        url: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<Response<ureq::Body>> {
        self.send_with(method, url, Payload::json(body), etag, &[], method == Method::Get)
    }

    /// `safe` marks a request that may be sent again: a read, or a write the
    /// API makes idempotent. Anything else is sent once.
    fn send_with(
        &self,
        method: Method,
        url: &str,
        body: Payload<'_>,
        etag: Option<&str>,
        own: &[(String, String)],
        safe: bool,
    ) -> Result<Response<ureq::Body>> {
        let mut tries = 0u64;
        loop {
            tries += 1;
            self.check()?;
            let result = self.follow(method, url, body, etag, own);
            let retry_after = match &result {
                // A POST that may have reached the provider isn't sent again: the
                // caller reconciles instead, so nothing starts twice.
                Err(e) => (safe && e.is::<ureq::Error>()).then(|| Duration::from_secs(2 * tries)),
                Ok(r) => {
                    let s = r.status().as_u16();
                    let limited = (s == 429
                        || (s == 403 && r.headers().get("x-ratelimit-remaining").is_some_and(|v| v == "0")))
                        && (safe || self.retry_limited_writes);
                    if limited {
                        let wait = r
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                            .or_else(|| {
                                let reset = r.headers().get("x-ratelimit-reset")?.to_str().ok()?.parse::<u64>().ok()?;
                                Some(reset.saturating_sub(crate::time::now_s()) + 1)
                            })
                            .unwrap_or(30);
                        Some(Duration::from_secs(wait.min(120)))
                    } else if s >= 500 && safe {
                        Some(Duration::from_secs(2 * tries))
                    } else {
                        None
                    }
                }
            };
            match retry_after {
                Some(wait) if tries < 5 => self.pause(wait)?,
                _ => return result.with_context(|| format!("can't reach {}", self.service)),
            }
        }
    }

    fn fail(&self, method: &str, path: &str, resp: Response<ureq::Body>) -> anyhow::Error {
        let status = resp.status().as_u16();
        if matches!(&self.auth, Auth::Bearer(b) if b.rotates()) {
            return anyhow!("{} answered {status} to {method} {path}", self.service);
        }
        let bytes = match self.read(resp, 10 << 20) {
            Ok(bytes) => bytes,
            Err(e) => return e.context(format!("{} answered {status}", self.service)),
        };
        let text = String::from_utf8_lossy(&bytes);
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("message").and_then(Value::as_str).map(String::from))
            .unwrap_or_else(|| text.chars().take(300).collect());
        anyhow!("{} answered {status} to {method} {path}: {message}", self.service)
    }

    /// GET a JSON answer. A 304 to a repeated poll returns the answer kept from before.
    pub fn get(&self, path: &str) -> Result<Value> {
        self.get_if_there(path)?.ok_or_else(|| anyhow!("{} answered 404 to GET {path}: Not Found", self.service))
    }

    /// Like get, but None for a 404 (a run GitHub hasn't finished making yet).
    pub fn get_if_there(&self, path: &str) -> Result<Option<Value>> {
        let url = self.url(path);
        let cached = self.etags.lock().ok().and_then(|m| m.get(&url).cloned());
        let resp = self.send(Method::Get, &url, None, cached.as_ref().map(|c| c.0.as_str()))?;
        let status = resp.status().as_u16();
        if status == 304
            && let Some((_, v)) = cached
        {
            return Ok(Some(v));
        }
        if status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(self.fail("GET", path, resp));
        }
        let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok()).map(String::from);
        let value: Value = serde_json::from_slice(&self.read(resp, 64 << 20)?)?;
        if let (Some(tag), Ok(mut m)) = (etag, self.etags.lock()) {
            m.insert(url, (tag, value.clone()));
        }
        Ok(Some(value))
    }

    /// A Usage API result is incomplete until every page has been read.
    pub(crate) fn usage_page(&self, path: &str, body: &Value) -> Result<(Value, Option<String>)> {
        let resp = self.send(Method::Post, &self.url(path), Some(body), None)?;
        anyhow::ensure!(resp.status().as_u16() == 200, "usage request failed");
        let next = resp.headers().get("opc-next-page").map(|v| v.to_str().map(str::to_owned)).transpose()?;
        Ok((serde_json::from_slice(&self.read(resp, 16 << 20)?)?, next))
    }

    /// POST, returning the status and the JSON answer if there is one.
    pub fn post(&self, path: &str, body: Option<&Value>) -> Result<(u16, Option<Value>)> {
        let resp = self.send(Method::Post, &self.url(path), body, None)?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(self.fail("POST", path, resp));
        }
        let bytes = self.read(resp, 10 << 20)?;
        Ok((status, serde_json::from_slice(&bytes).ok()))
    }

    /// Any method, any status back with its JSON answer (or the text, as `message`), for
    /// an API whose refusals carry meaning (Oracle's 409 while an instance changes, its
    /// capacity refusals). A POST or PUT that may have reached the API isn't sent again.
    pub fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        let resp = self.send(method, &self.url(path), body, None)?;
        let status = resp.status().as_u16();
        let bytes = self.read(resp, 16 << 20)?;
        let text = String::from_utf8_lossy(&bytes);
        let value = serde_json::from_str(&text)
            .unwrap_or_else(|_| serde_json::json!({ "message": text.chars().take(300).collect::<String>() }));
        Ok((status, value))
    }

    /// Any method with headers of its own, which go only to the API's origin.
    /// Every status comes back with its JSON answer and Retry-After. A write
    /// that may have reached the API isn't sent again.
    pub fn request(&self, method: Method, path: &str, body: Option<&Value>, own: &[(String, String)]) -> Result<Reply> {
        let resp = self.send_with(method, &self.url(path), Payload::json(body), None, own, method == Method::Get)?;
        let status = resp.status().as_u16();
        let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok());
        let bytes = self.read(resp, 16 << 20)?;
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok(Reply { status, body, retry_after })
    }

    /// Any method and body, every status back as bytes with AWS's error type.
    /// `safe` lets a read or an idempotent write be retried like a GET.
    pub fn exchange(
        &self,
        method: Method,
        path: &str,
        body: Option<(&str, &[u8])>,
        own: &[(String, String)],
        safe: bool,
    ) -> Result<Raw> {
        let payload = body.map_or(Payload::Empty, |(kind, bytes)| Payload::Bytes(kind, bytes));
        let resp = self.send_with(method, &self.url(path), payload, None, own, safe)?;
        let status = resp.status().as_u16();
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::trim);
        let error_type = header("x-amzn-errortype")
            .map(|v| v.split(':').next().unwrap_or_default().to_owned())
            .filter(|v| !v.is_empty());
        let body = self.read(resp, 16 << 20)?;
        Ok(Raw { status, body, error_type })
    }

    pub fn result_archive(&self, path: &str) -> Result<Vec<u8>> {
        let resp = self.send(Method::Get, &self.url(path), None, None)?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(self.fail("GET", path, resp));
        }
        self.read(resp, crate::results::MAX_ARCHIVE + (1 << 20))
    }

    /// GET raw bytes.
    pub fn download(&self, path: &str) -> Result<Vec<u8>> {
        self.download_if_there(path)?.ok_or_else(|| anyhow!("{} answered 404 to GET {path}", self.service))
    }

    /// Like download, but None for a 404 (a log not there yet).
    pub fn download_if_there(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let resp = self.send(Method::Get, &self.url(path), None, None)?;
        match resp.status().as_u16() {
            404 => Ok(None),
            s if (200..300).contains(&s) => Ok(Some(self.read(resp, 4 << 30)?)),
            _ => Err(self.fail("GET", path, resp)),
        }
    }
}

/// Seconds since the epoch from an RFC 3339 UTC time ("2026-12-01T18:33:17Z").
pub fn parse_time(text: &str) -> Option<u64> {
    let t = text.trim();
    let (date, rest) = t.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>());
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let clock: String = rest.chars().take(8).collect();
    let mut c = clock.split(':').map(|p| p.parse::<i64>());
    let (hh, mm, ss) = (c.next()?.ok()?, c.next()?.ok()?, c.next()?.ok()?);
    // Howard Hinnant's days-from-civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86400 + hh * 3600 + mm * 60 + ss).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_times() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-12-01T16:48:10Z"), Some(1_796_143_690));
        assert_eq!(parse_time("2000-02-29T23:59:59.123Z"), Some(951_868_799));
        assert_eq!(parse_time("nonsense"), None);
    }

    #[test]
    fn the_credential_stays_on_its_origins() {
        let mut c = Api::circleci("https://circleci.com/api/v2", "t");
        assert!(c.may_authenticate("https://circleci.com/api/v2/me"));
        assert!(!c.may_authenticate("https://output.circle-artifacts.com/output/job/x"));
        c.trust_hosts(&["output.circle-artifacts.com".into()]);
        assert!(c.may_authenticate("https://output.circle-artifacts.com/output/job/x"));
        assert!(!c.may_authenticate("https://other.output.circle-artifacts.com/job"));
        assert!(!c.may_authenticate("https://output.circle-artifacts.com:8443/job"));
        assert!(!c.may_authenticate("http://output.circle-artifacts.com/x"), "only over https");
        assert!(!c.may_authenticate("https://circleci-tasks-prod.s3.us-east-1.amazonaws.com/x"));
        assert!(!c.may_authenticate("https://evil-circle-artifacts.com/x"));
        assert!(!c.may_authenticate("https://circleci.com.evil.example/x"));
        let g = Api::github("https://api.github.com", "t");
        assert!(g.may_authenticate("https://api.github.com/repos/o/r"));
        assert!(!g.may_authenticate("https://pipelines.actions.githubusercontent.com/x"));
        let local = Api::github("http://127.0.0.1:5000", "t");
        assert!(local.may_authenticate("http://127.0.0.1:5000/repos"));
        assert!(!local.may_authenticate("http://127.0.0.1:5001/blob"), "another port is another origin");
    }

    #[test]
    fn a_trusted_origin_is_exact_and_adds_to_the_trusted_hosts() {
        let mut c = Api::circleci("https://circleci.com/api/v2", "t");
        c.trust_origin("https://output.circle-artifacts.com").unwrap();
        c.trust_hosts(&["downloads.example".into()]);
        assert!(c.may_authenticate("https://output.circle-artifacts.com/output/job/x/artifacts/0/xt/log.txt"));
        assert!(c.may_authenticate("https://output.circle-artifacts.com:443/x"), "the default port is the same origin");
        assert!(c.may_authenticate("https://downloads.example/x"), "trusting hosts keeps the origin");
        assert!(!c.may_authenticate("http://output.circle-artifacts.com/x"));
        assert!(!c.may_authenticate("https://output.circle-artifacts.com:8443/x"));
        assert!(!c.may_authenticate("https://circleci-tasks-prod.s3.us-east-1.amazonaws.com/x"));
        let mut local = Api::circleci("http://127.0.0.1:5000", "t");
        local.trust_origin("http://127.0.0.1:5001/").unwrap();
        assert!(local.may_authenticate("http://127.0.0.1:5001/output/job/x"));
        assert!(!local.may_authenticate("http://127.0.0.1:5002/output/job/x"));
        assert!(local.trust_origin("http://user:pass@127.0.0.1:5003").is_err(), "no credentials in the URL");
        assert!(local.trust_origin("not a url").is_err());
    }

    #[test]
    fn locations_resolve() {
        assert_eq!(resolve("https://a.example/x/y", "https://b.example/z").unwrap().as_str(), "https://b.example/z");
        assert_eq!(resolve("https://a.example/x/y", "/z").unwrap().as_str(), "https://a.example/z");
        assert_eq!(resolve("https://a.example/x/y", "//b.example/z").unwrap().as_str(), "https://b.example/z");
        assert_eq!(resolve("https://a.example/x/y", "../z").unwrap().as_str(), "https://a.example/z");
        assert_eq!(resolve("https://a.example/x/y?a", "?b#c").unwrap().as_str(), "https://a.example/x/y?b");
        assert!(resolve("https://a.example/x/y", "//user@b.example").is_err());
        assert!(resolve("https://a.example/x/y", "file:///etc/hosts").is_err());
        assert_eq!(resolve("https://a.example/x/y", "z").unwrap().as_str(), "https://a.example/x/z");
    }
}
