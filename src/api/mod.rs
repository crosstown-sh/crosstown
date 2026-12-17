//! Single-session loopback console. The capability travels in the URL
//! fragment at bootstrap, then only in an Authorization header.
mod billing;
mod connections;
mod data;
mod log;
mod login;
mod pairing;
mod probe;
mod requests;
mod terminal;

use crate::{
    signals::{self, Signals},
    state::State,
};
use anyhow::{Context, Result, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::json;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const PERIOD: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 24;

pub fn ps(state: &State, all: bool) -> Result<i32> {
    let rows = data::runs(state, if all { usize::MAX } else { 0 })?;
    println!("{}", serde_json::to_string_pretty(&json!({"version":1,"runs":rows}))?);
    Ok(0)
}

fn valid_run(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A desktop admin console ends after a quiet period and at a hard cap.
/// Only an authenticated POST counts as use. The page posts /v1/activity
/// while someone types, clicks or scrolls, and every change is a POST.
/// Event streams, snapshots and log reads poll, so they never extend it.
struct Expiry {
    idle: Option<Duration>,
    end: Option<Instant>,
    used: Mutex<Instant>,
}

impl Expiry {
    fn new(idle: Option<u64>, lifetime: Option<u64>, now: Instant) -> Option<Self> {
        (idle.is_some() || lifetime.is_some()).then(|| Self {
            idle: idle.map(Duration::from_secs),
            end: lifetime.map(|s| now + Duration::from_secs(s)),
            used: Mutex::new(now),
        })
    }

    fn touch(&self, now: Instant) {
        let mut used = self.used.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *used = (*used).max(now);
    }

    fn idle_deadline(&self) -> Option<Instant> {
        let used = *self.used.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.idle.map(|idle| used + idle)
    }

    fn expired(&self, now: Instant) -> bool {
        self.idle_deadline().into_iter().chain(self.end).any(|deadline| now >= deadline)
    }

    /// Unix seconds, so the page can count down with its own clock.
    fn describe(&self, now: Instant) -> serde_json::Value {
        let unix = |at: Instant| crate::time::now_s() + at.saturating_duration_since(now).as_secs();
        json!({
            "idle_seconds": self.idle.map(|d| d.as_secs()),
            "idle_deadline": self.idle_deadline().map(unix),
            "deadline": self.end.map(unix),
        })
    }
}

/// Marks a configuration that could not be read or parsed, as opposed to
/// a failure while building the snapshot from a valid one.
#[derive(Debug)]
struct ConfigProblem;

impl std::fmt::Display for ConfigProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot use the configuration")
    }
}

/// What the page shows when it cannot have a snapshot. A configuration
/// error names only the file. TOML errors drop the excerpt of the file,
/// which could hold a secret, and keep the position and the reason.
fn problem(err: &anyhow::Error) -> serde_json::Value {
    if err.downcast_ref::<ConfigProblem>().is_none() {
        return json!({"version":1,"kind":"state"});
    }
    let path = crate::config::config_path();
    let file = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let home = crate::config::home();
    let parts: Vec<String> = err
        .chain()
        .skip(1)
        .map(|cause| match cause.downcast_ref::<toml::de::Error>() {
            Some(toml) => {
                let text = toml.to_string();
                let at = text.lines().next().and_then(|l| l.strip_prefix("TOML parse error at line "));
                let reason = toml.message().trim().replace('\n', "; ");
                at.map_or(reason.clone(), |at| format!("Line {at}: {reason}"))
            }
            None => {
                let mut text = cause.to_string().replace(&*path.to_string_lossy(), &file);
                if home.parent().is_some() {
                    text = text.replace(&*home.to_string_lossy(), "~");
                }
                text
            }
        })
        .collect();
    let mut message = parts.join(": ");
    if message.chars().count() > 600 {
        message = message.chars().take(599).chain(['…']).collect();
    }
    json!({"version":1,"kind":"config","file":file,"message":message})
}

struct Server {
    host: String,
    auth: String,
    state: Option<State>,
    allow_empty: bool,
    approvals: bool,
    controls: bool,
    probes: Option<ring::hmac::Key>,
    billing: Option<billing::Reviews>,
    submit: bool,
    onboarding: Option<ring::hmac::Key>,
    connections: Option<ring::hmac::Key>,
    login_queue: Option<ring::hmac::Key>,
    sign_in: Arc<login::SignIn>,
    pairing: Option<Mutex<crate::identity::pair::Vault>>,
    workers: requests::Workers,
    terminals: terminal::Terminals,
    cached: Mutex<Option<(Instant, Arc<str>)>>,
    expiry: Option<Expiry>,
}

impl Server {
    // Bind each probe to the bytes that produced the displayed target.
    // Never reread the file between checking a review and using its config.
    fn with_config<T>(&self, f: impl FnOnce(&crate::config::Config, &str) -> Result<T>) -> Result<T> {
        let mut reached = false;
        let call = |cfg: &crate::config::Config, raw: &str| {
            reached = true;
            f(cfg, raw)
        };
        let result = if self.onboarding.is_some() {
            crate::onboard::with_config(false, call)
        } else {
            let path = crate::config::config_path();
            match std::fs::read_to_string(&path) {
                Ok(text) => Ok(text),
                Err(err) if self.allow_empty && err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
                Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
            }
            .and_then(|content| {
                let mut cfg = crate::config::Config::parse_for_console(&content, self.allow_empty)?;
                cfg.path = path;
                call(&cfg, &content)
            })
        };
        // Anything that failed before the callback ran is the file itself.
        result.map_err(|err| if reached { err } else { err.context(ConfigProblem) })
    }

    fn snapshot(&self) -> Result<Arc<str>> {
        let mut cache = self.cached.lock().ok().context("cache unavailable")?;
        if let Some((at, value)) = &*cache
            && at.elapsed() < PERIOD
        {
            return Ok(Arc::clone(value));
        }
        let mut next = match &self.state {
            Some(state) => self.with_config(|cfg, raw| {
                let mut next = data::snapshot(state, cfg)?;
                self.login_reviews(&mut next, cfg, raw)?;
                self.connection_reviews(&mut next, cfg, state, raw)?;
                if self.onboarding.is_some() && next["spending"].is_object() {
                    next["connection_requests"] = json!(crate::onboard::connections::proposals(state, cfg)?);
                }
                if let Some(billing) = &self.billing {
                    billing.describe(&mut next, cfg, raw)?;
                }
                if let Some(key) = &self.probes {
                    probe::reviews(&mut next, cfg, raw, key)?;
                }
                // A periodic `tailscale status` only. Never SSH from here.
                if let Some(tailnet) = crate::onboard::finder::summary(raw) {
                    next["tailnet"] = tailnet;
                }
                Ok(next)
            })?,
            None => data::demo(),
        };
        next["approvals"] = self.approvals.into();
        next["controls"] = self.controls.into();
        next["connections"] = self.connections.is_some().into();
        next["billing"] = self.billing.is_some().into();
        next["probes"] = self.probes.is_some().into();
        next["submit"] = self.submit.into();
        next["pairing"] = self.pairing.is_some().into();
        next["onboard"] = self.onboarding.is_some().into();
        next["login_queue"] = self.login_queue.is_some().into();
        if let Some(expiry) = &self.expiry {
            next["expiry"] = expiry.describe(Instant::now());
        }
        if self.submit {
            next["submit_cwd"] = std::env::current_dir()?.to_string_lossy().as_ref().into();
        }
        if let Some(state) = self.state.as_ref().filter(|_| self.controls) {
            for target in next["targets"].as_array_mut().context("invalid targets")? {
                let (reason, revision) = state.hold_snapshot(target["name"].as_str().context("unknown target")?)?;
                target["hold"] = reason.into();
                target["hold_revision"] = revision.into();
            }
        }
        let value: Arc<str> = next.to_string().into();
        *cache = Some((Instant::now(), value.clone()));
        Ok(value)
    }

    fn detail(&self, id: &str) -> Option<String> {
        if !valid_run(id) {
            return None;
        }
        Some(
            match &self.state {
                None => data::example(id)?,
                Some(state) => data::detail(state, id).ok()?,
            }
            .to_string(),
        )
    }

    fn authorize(&self, request: &httparse::Request<'_, '_>) -> bool {
        let post = request.method == Some("POST");
        let log_search = post && request.path.and_then(log::search_id).is_some();
        let json_body = log_search
            || (self.pairing.is_some() && request.path == Some("/v1/pairing"))
            || (self.onboarding.is_some()
                && matches!(
                    request.path,
                    Some(
                        "/v1/onboarding/discover"
                            | "/v1/onboarding/machines"
                            | "/v1/onboarding/manage-preview"
                            | "/v1/onboarding/manage-apply"
                            | "/v1/onboarding/preview"
                            | "/v1/onboarding/apply"
                            | "/v1/onboarding/shims"
                            | "/v1/onboarding/overflow-preview"
                            | "/v1/onboarding/overflow-apply"
                    )
                ))
            || self.submit
                && request.path.is_some_and(|p| {
                    p.strip_prefix("/v1/requests/")
                        .or_else(|| p.strip_prefix("/v1/terminals/"))
                        .is_some_and(crate::state::request::valid)
                });
        let mut length = None;
        let mut content_type = None;
        let mut host = None;
        let mut origin = None;
        let mut token = None;
        for h in request.headers.iter() {
            let slot = match h.name.to_ascii_lowercase().as_str() {
                "host" => &mut host,
                "origin" => &mut origin,
                "authorization" => &mut token,
                "sec-fetch-site" if !matches!(h.value, b"same-origin" | b"none") => return false,
                "content-type" if post && json_body => &mut content_type,
                "content-length" if post && (json_body || h.value == b"0") => &mut length,
                "transfer-encoding" | "content-length" | "upgrade" => return false,
                _ => continue,
            };
            if slot.replace(h.value).is_some() {
                return false;
            }
        }
        if host != Some(self.host.as_bytes()) || origin.is_some_and(|s| s != format!("http://{}", self.host).as_bytes())
        {
            return false;
        }
        if post && json_body && !content_type.is_some_and(|t: &[u8]| t.eq_ignore_ascii_case(b"application/json")) {
            return false;
        }
        if post
            && (!(log_search
                || (self.expiry.is_some() && request.path == Some("/v1/activity"))
                || self.approvals
                || self.controls
                || self.probes.is_some()
                || self.billing.is_some()
                || self.submit
                || self.onboarding.is_some()
                || self.login_queue.is_some()
                || self.pairing.is_some())
                || origin.is_none()
                || length.is_none())
        {
            return false;
        }
        !post
            && matches!(
                request.path,
                Some(
                    "/" | "/crosstown.svg"
                        | "/app.css"
                        | "/app.js"
                        | "/terminal.js"
                        | "/connections.js"
                        | "/onboard.js"
                        | "/pairing.js"
                        | "/inter.woff2"
                        | "/plex-400.woff2"
                        | "/plex-500.woff2"
                        | "/credits.txt"
                )
            )
            || token.is_some_and(|value| bool::from(value.ct_eq(self.auth.as_bytes())))
    }

    fn decide(&self, socket: &mut TcpStream, request: &httparse::Request<'_, '_>) -> Result<()> {
        let Some(state) = &self.state else { return error(socket, "403 Forbidden") };
        let path = request.path.unwrap_or_default();
        let Some((resource, action)) = path.rsplit_once('/') else {
            return error(socket, "404 Not Found");
        };
        let (status, receipt) = if let Some(target) = resource.strip_prefix("/v1/targets/") {
            if matches!(action, "login" | "check-login" | "cancel-login") {
                return self.provider_login(socket, state, target, action, request);
            }
            if action == "app-installation" {
                return self.app_installation(socket, target, request);
            }
            if action == "test-connection" {
                return self.test_connection(socket, state, target, request);
            }
            if action == "refresh-usage" {
                return self.refresh_usage(socket, state, target, request);
            }
            if action == "probe" {
                return self.probe(socket, state, target, request);
            }
            if !self.controls {
                return error(socket, "403 Forbidden");
            }
            let hold = match action {
                "hold" => true,
                "unhold" => false,
                _ => return error(socket, "404 Not Found"),
            };
            if matches!(target, "." | "..") || !crate::config::valid_name(target) {
                return error(socket, "404 Not Found");
            }
            let Ok(cfg) = crate::config::Config::load() else {
                return error(socket, "503 Service Unavailable");
            };
            if cfg.target(target).is_err() {
                return error(socket, "404 Not Found");
            }
            let Some(revision) = revision(request) else {
                return error(socket, "428 Precondition Required");
            };
            if state.change_hold(target, revision, hold).is_err() {
                return error(socket, "409 Conflict");
            }
            ("200 OK", json!({"version":1,"target":target,"held":hold}))
        } else if let Some(id) = resource.strip_prefix("/v1/runs/") {
            if id.len() != 22
                || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                || state.run_dir(id).is_symlink()
            {
                return error(socket, "404 Not Found");
            }
            match action {
                "cancel" if self.controls => {
                    // Request cancellation from the original owner. Never wait
                    // for provider cleanup on the HTTP thread or retry an orphan.
                    let Ok(run) = state.read_meta(id) else {
                        return error(socket, "404 Not Found");
                    };
                    if !run.is_live()
                        || run.pid < 2
                        || crate::identity::agent::check_run(state, &run).is_err()
                        || !state.signal_owner(&run, libc::SIGTERM)
                    {
                        return error(socket, "409 Conflict");
                    }
                    ("202 Accepted", json!({"version":1,"run":id,"cancellation_requested":true}))
                }
                "approve" | "deny" if self.approvals => {
                    let Some(revision) = revision(request) else {
                        return error(socket, "428 Precondition Required");
                    };
                    let deny = action == "deny";
                    if let Err(e) = crate::identity::approval::decide_reviewed(state, id, deny, revision) {
                        eprintln!("xt: could not answer approval for {id}: {e:#}");
                        return error(socket, "409 Conflict");
                    }
                    ("200 OK", json!({"version":1,"run":id,"approved":!deny}))
                }
                "cancel" | "approve" | "deny" => return error(socket, "403 Forbidden"),
                _ => return error(socket, "404 Not Found"),
            }
        } else {
            return error(socket, "404 Not Found");
        };
        if let Ok(mut cache) = self.cached.lock() {
            *cache = None;
        }
        response(socket, status, "application/json", Some(&receipt.to_string()))
    }

    fn handle(&self, mut socket: TcpStream) -> Result<()> {
        // Darwin can inherit O_NONBLOCK from the listening socket. A
        // partial header must wait for the rest under the read deadline.
        socket.set_nonblocking(false)?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let deadline = Instant::now() + TIMEOUT;
        let mut buf = zeroize::Zeroizing::new([0; 8192]);
        let mut end = 0;
        loop {
            socket.set_read_timeout(Some(deadline.checked_duration_since(Instant::now()).context("timeout")?))?;
            let n = socket.read(&mut buf[end..])?;
            if n == 0 {
                return Ok(());
            }
            end += n;
            let mut headers = [httparse::EMPTY_HEADER; 48];
            let mut req = httparse::Request::new(&mut headers);
            let size = match req.parse(&buf[..end]) {
                Ok(httparse::Status::Partial) if end < buf.len() => continue,
                Ok(httparse::Status::Complete(size))
                    if req.version == Some(1) && matches!(req.method, Some("GET" | "POST")) =>
                {
                    size
                }
                _ => return error(&mut socket, "400 Bad Request"),
            };
            if !self.authorize(&req) {
                return error(&mut socket, "403 Forbidden");
            }
            let post = req.method == Some("POST");
            let path = req.path.unwrap_or_default();
            if post && let Some(expiry) = &self.expiry {
                expiry.touch(Instant::now());
                if let Ok(mut cache) = self.cached.lock() {
                    *cache = None;
                }
            }
            if post
                && size == end
                && let Some((id, action)) = path.strip_prefix("/v1/sessions/").and_then(|s| s.split_once('/'))
            {
                let from = match action {
                    "attach" => None,
                    "restore" => Some(0),
                    _ => {
                        let Some(offset) = action
                            .strip_prefix("restore?from=")
                            .and_then(|s| s.parse::<u64>().ok().filter(|n| n.to_string() == s))
                        else {
                            return error(&mut socket, "404 Not Found");
                        };
                        Some(offset)
                    }
                };
                return self.attach(socket, id, from);
            }
            let terminal = path.strip_prefix("/v1/terminals/");
            let onboarding = path.strip_prefix("/v1/onboarding/");
            let pairing = (path == "/v1/pairing").then_some("pairing");
            let search = log::search_id(path);
            if let Some(resource) =
                path.strip_prefix("/v1/requests/").or(terminal).or(onboarding).or(pairing).or(search)
            {
                let allowed = if search.is_some() {
                    post
                } else if pairing.is_some() {
                    self.pairing.is_some()
                } else if onboarding.is_some() {
                    self.onboarding.is_some()
                } else {
                    self.submit
                };
                if !allowed {
                    return error(&mut socket, "403 Forbidden");
                }
                if post {
                    let len = req
                        .headers
                        .iter()
                        .find(|h| h.name.eq_ignore_ascii_case("content-length"))
                        .and_then(|h| std::str::from_utf8(h.value).ok())
                        .filter(|v| v.bytes().all(|b| b.is_ascii_digit()) && (v.len() == 1 || !v.starts_with('0')))
                        .and_then(|v| v.parse::<usize>().ok());
                    let Some(len) = len else { return error(&mut socket, "400 Bad Request") };
                    if len > requests::MAX_BODY {
                        return error(&mut socket, "413 Content Too Large");
                    }
                    if end - size > len {
                        return error(&mut socket, "400 Bad Request");
                    }
                    let mut body = zeroize::Zeroizing::new(vec![0; len]);
                    let mut have = end - size;
                    body[..have].copy_from_slice(&buf[size..end]);
                    while have < len {
                        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                            return error(&mut socket, "408 Request Timeout");
                        };
                        socket.set_read_timeout(Some(remaining))?;
                        match socket.read(&mut body[have..]) {
                            Ok(0) => return error(&mut socket, "400 Bad Request"),
                            Ok(n) => have += n,
                            Err(_) => return error(&mut socket, "408 Request Timeout"),
                        }
                    }
                    if let Some(id) = search {
                        return self.search_log(&mut socket, id, &body);
                    }
                    if pairing.is_some() {
                        return self.pair(&mut socket, &body);
                    }
                    if onboarding.is_some() {
                        return self.onboard(&mut socket, resource, &req, Some(&body));
                    }
                    if terminal.is_some() {
                        return self.input(&mut socket, resource, &body);
                    }
                    return self.operation(&mut socket, resource, Some(&body));
                }
                if terminal.is_some() || pairing.is_some() {
                    return error(&mut socket, "404 Not Found");
                }
                if end == size {
                    if onboarding.is_some() {
                        return self.onboard(&mut socket, resource, &req, None);
                    }
                    return self.operation(&mut socket, resource, None);
                }
            }
            if size != end {
                return error(&mut socket, "400 Bad Request");
            }
            if path == "/v1/activity" {
                let Some(expiry) = self.expiry.as_ref().filter(|_| post) else {
                    return error(&mut socket, "404 Not Found");
                };
                let body = json!({"version":1,"expiry":expiry.describe(Instant::now())}).to_string();
                return response(&mut socket, "200 OK", "application/json", Some(&body));
            }
            if path == "/v1/login-queue" || path.starts_with("/v1/login-queue/") {
                let (Some(state), Some(key)) = (&self.state, &self.login_queue) else {
                    return error(&mut socket, "403 Forbidden");
                };
                let change = match (post, path) {
                    (false, "/v1/login-queue") => None,
                    (true, "/v1/login-queue/install" | "/v1/login-queue/remove") => {
                        let Some(tag) = revision(&req) else { return error(&mut socket, "428 Precondition Required") };
                        Some((path.ends_with("/remove"), tag))
                    }
                    _ => return error(&mut socket, "404 Not Found"),
                };
                return match crate::gate::service::login_queue(state, key, change) {
                    Ok(Some(value)) => response(&mut socket, "200 OK", "application/json", Some(&value.to_string())),
                    Ok(None) => error(&mut socket, "409 Conflict"),
                    Err(_) => error(&mut socket, "503 Service Unavailable"),
                };
            }
            if post {
                return self.decide(&mut socket, &req);
            }
            let mut send = |mime: &str, body: &str| response(&mut socket, "200 OK", mime, Some(body));
            match req.path.unwrap_or_default() {
                "/v1/connections" => {
                    return send("application/json", &crate::onboard::connections::library()?.to_string());
                }
                "/" => return send("text/html", include_str!("index.html")),
                "/crosstown.svg" => {
                    return send("image/svg+xml", include_str!("../../assets/Crosstown.icon/Assets/signal.svg"));
                }
                "/app.css" => return send("text/css", include_str!("app.css")),
                "/app.js" => {
                    return send("text/javascript", concat!(include_str!("app.js"), "\n", include_str!("watch.js")));
                }
                "/pairing.js" => return send("text/javascript", include_str!("pairing.js")),
                "/connections.js" => return send("text/javascript", include_str!("connections.js")),
                "/onboard.js" => return send("text/javascript", include_str!("onboard.js")),
                "/terminal.js" => return send("text/javascript", include_str!("terminal.js")),
                "/credits.txt" => return send("text/plain", include_str!("fonts/credits.txt")),
                "/inter.woff2" => return font(&mut socket, include_bytes!("fonts/inter-latin-wght.woff2")),
                "/plex-400.woff2" => return font(&mut socket, include_bytes!("fonts/plex-mono-latin-400.woff2")),
                "/plex-500.woff2" => return font(&mut socket, include_bytes!("fonts/plex-mono-latin-500.woff2")),
                "/v1/events" => return self.events(socket),
                "/v1/snapshot" => {
                    return match self.snapshot() {
                        Ok(value) => send("application/json", &value),
                        Err(err) => response(
                            &mut socket,
                            "503 Service Unavailable",
                            "application/json",
                            Some(&problem(&err).to_string()),
                        ),
                    };
                }
                path => {
                    if let Some(month) = path.strip_prefix("/v1/usage/")
                        && let Some(state) = &self.state
                    {
                        if !crate::state::budget::valid_month(month) {
                            return error(&mut socket, "400 Bad Request");
                        }
                        return match self.with_config(|cfg, _| state.usage_report(cfg, month)) {
                            Ok(report) => send("application/json", &serde_json::to_string(&report)?),
                            Err(_) => error(&mut socket, "503 Service Unavailable"),
                        };
                    }
                    if let Some((id, query)) = path.strip_prefix("/v1/runs/").and_then(|p| p.split_once("/log")) {
                        let cursor = if query.is_empty() {
                            None
                        } else {
                            let Some(offset) = query
                                .strip_prefix("?from=")
                                .and_then(|s| s.parse::<u64>().ok().filter(|n| n.to_string() == s))
                            else {
                                return error(&mut socket, "404 Not Found");
                            };
                            Some(offset)
                        };
                        return self.follow_log(socket, id, cursor);
                    }
                    if let Some(value) = path.strip_prefix("/v1/runs/").and_then(|id| self.detail(id)) {
                        return send("application/json", &value);
                    }
                    return error(&mut socket, "404 Not Found");
                }
            }
        }
    }

    fn onboard(
        &self,
        socket: &mut TcpStream,
        resource: &str,
        req: &httparse::Request<'_, '_>,
        body: Option<&[u8]>,
    ) -> Result<()> {
        let Some(key) = &self.onboarding else { return error(socket, "403 Forbidden") };
        let value = match (resource, body) {
            ("overflow-preview" | "overflow-apply", Some(body)) => {
                let Some(state) = &self.state else { return error(socket, "403 Forbidden") };
                let Some(tag) = revision(req) else { return error(socket, "428 Precondition Required") };
                let Ok(policy) = serde_json::from_slice::<crate::shims::policy::Policy>(body) else {
                    return error(socket, "400 Bad Request");
                };
                match crate::shims::overflow(state, key, policy, tag, resource == "overflow-apply") {
                    Ok(view) => view,
                    Err(_) => return error(socket, "409 Conflict"),
                }
            }
            ("shims", body) => {
                let Some(state) = &self.state else { return error(socket, "403 Forbidden") };
                let change = if let Some(body) = body {
                    let Some(tag) = revision(req) else { return error(socket, "428 Precondition Required") };
                    let Ok(change) = serde_json::from_slice::<crate::shims::Change>(body) else {
                        return error(socket, "400 Bad Request");
                    };
                    Some((change, tag))
                } else {
                    None
                };
                match crate::shims::console(state, key, change) {
                    Ok(view) => view,
                    Err(_) if body.is_some() => return error(socket, "409 Conflict"),
                    Err(_) => return error(socket, "503 Service Unavailable"),
                }
            }
            ("discover", Some(body)) => {
                if self.connections.is_none() {
                    return error(socket, "403 Forbidden");
                }
                let Ok(query) = serde_json::from_slice::<crate::onboard::discovery::Discover>(body) else {
                    return error(socket, "400 Bad Request");
                };
                match query.read() {
                    Ok(value) => value,
                    Err(e) => {
                        return response(
                            socket,
                            "400 Bad Request",
                            "application/json",
                            Some(&json!({"error":crate::onboard::explanation(&e)}).to_string()),
                        );
                    }
                }
            }
            ("github-workflow", None) => {
                if self.connections.is_none() {
                    return error(socket, "403 Forbidden");
                }
                let contents = crate::kind::github::workflow();
                let sha = ring::digest::digest(&ring::digest::SHA256, contents.as_bytes());
                json!({"version":1,"path":".github/workflows/xt.yml","sha256":crate::identity::hex(sha.as_ref()),"contents":contents})
            }
            ("machines", Some(body)) => {
                let Ok(query) = serde_json::from_slice::<crate::onboard::finder::Request>(body) else {
                    return error(socket, "400 Bad Request");
                };
                match crate::onboard::finder::find(&query.into()) {
                    Ok(value) => value,
                    Err(e) => {
                        return response(
                            socket,
                            "503 Service Unavailable",
                            "application/json",
                            Some(&json!({"error":crate::onboard::explanation(&e)}).to_string()),
                        );
                    }
                }
            }
            ("ssh" | "tailnet", None) => match crate::onboard::candidates(resource == "tailnet") {
                Ok(data) => data,
                Err(_) => return error(socket, "503 Service Unavailable"),
            },
            ("preview" | "apply" | "manage-preview" | "manage-apply", Some(body)) => {
                let expected = if matches!(resource, "apply" | "manage-apply") {
                    let Some(tag) = revision(req) else { return error(socket, "428 Precondition Required") };
                    Some(tag)
                } else {
                    None
                };
                let result = if resource.starts_with("manage-") {
                    let (Some(key), Some(state)) = (&self.connections, &self.state) else {
                        return error(socket, "403 Forbidden");
                    };
                    crate::onboard::manage::console(state, key, body, expected)
                } else {
                    crate::onboard::configure(key, body, expected)
                };
                match result {
                    Ok(receipt) => {
                        if expected.is_some()
                            && let Ok(mut cache) = self.cached.lock()
                        {
                            *cache = None;
                        }
                        receipt
                    }
                    Err(_) if expected.is_some() && resource == "apply" => return error(socket, "409 Conflict"),
                    Err(err) if expected.is_some() => {
                        return response(
                            socket,
                            "409 Conflict",
                            "application/json",
                            Some(&json!({"error":crate::onboard::explanation(&err)}).to_string()),
                        );
                    }
                    Err(err) => {
                        let reason = crate::onboard::explanation(&err);
                        return response(
                            socket,
                            "400 Bad Request",
                            "application/json",
                            Some(&json!({"error":reason}).to_string()),
                        );
                    }
                }
            }
            _ => return error(socket, "404 Not Found"),
        };
        response(socket, "200 OK", "application/json", Some(&value.to_string()))
    }

    // Keep the stream open through a broken configuration. The page shows
    // the problem and the next good snapshot replaces it.
    fn events(&self, mut socket: TcpStream) -> Result<()> {
        response(&mut socket, "200 OK", "text/event-stream", None)?;
        while !signals::stopping() {
            match self.snapshot() {
                Ok(snapshot) => write!(socket, "event: snapshot\ndata: {snapshot}\n\n")?,
                Err(err) => write!(socket, "event: problem\ndata: {}\n\n", problem(&err))?,
            }
            socket.flush()?;
            thread::sleep(PERIOD);
        }
        Ok(())
    }
}

fn error(socket: &mut TcpStream, status: &str) -> Result<()> {
    response(socket, status, "text/plain", Some(status))
}

fn response(socket: &mut TcpStream, status: &str, mime: &str, body: Option<&str>) -> Result<()> {
    send_bytes(socket, status, &format!("{mime}; charset=utf-8"), body.map(str::as_bytes))
}

// The console's fonts are the site's Latin subsets, built into the binary.
// Their licences are served at /credits.txt.
fn font(socket: &mut TcpStream, body: &[u8]) -> Result<()> {
    send_bytes(socket, "200 OK", "font/woff2", Some(body))
}

fn send_bytes(socket: &mut TcpStream, status: &str, content_type: &str, body: Option<&[u8]>) -> Result<()> {
    let length = body.map(|s| format!("Content-Length: {}\r\n", s.len())).unwrap_or_default();
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{length}Connection: close\r\n\
        Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
        Cross-Origin-Resource-Policy: same-origin\r\nCross-Origin-Opener-Policy: same-origin\r\n\
        Content-Security-Policy: default-src 'none'; img-src 'self'; font-src 'self'; script-src 'self'; style-src 'self'; \
        connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n\r\n"
    )?;
    if let Some(body) = body {
        socket.write_all(body)?;
    }
    Ok(())
}

fn session(host: String, state: Option<State>, options: &crate::cli::Ui) -> Result<(Server, String)> {
    let crate::cli::Ui { onboard, approvals, controls, submit, pairing, .. } = *options;
    let mut random = [0; 32];
    SystemRandom::new().fill(&mut random).map_err(|_| anyhow::anyhow!("no entropy for console session"))?;
    let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let review_key = || {
        ring::hmac::Key::generate(ring::hmac::HMAC_SHA256, &SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("no entropy for config review"))
    };
    let server = Server {
        allow_empty: pairing || options.parent_stdin || options.login_queue,
        billing: options.billing.then(review_key).transpose()?.map(billing::Reviews::new),
        login_queue: options.login_queue.then(review_key).transpose()?,
        onboarding: (onboard || options.connections).then(review_key).transpose()?,
        connections: options.connections.then(review_key).transpose()?,
        sign_in: Arc::default(),
        probes: options.probes.then(review_key).transpose()?,
        approvals,
        controls,
        submit,
        workers: requests::Workers::default(),
        terminals: terminal::Terminals::default(),
        host: host.clone(),
        auth: format!("Bearer {token}"),
        pairing: pairing.then(|| Mutex::new(crate::identity::pair::Vault::System)),
        state,
        cached: Mutex::new(None),
        expiry: Expiry::new(options.idle_timeout, options.lifetime, Instant::now()),
    };
    Ok((server, token))
}

pub fn serve(options: crate::cli::Ui, signals: &Signals) -> Result<i32> {
    let crate::cli::Ui {
        port,
        demo,
        approvals,
        controls,
        probes,
        submit,
        onboard,
        pairing,
        parent_stdin,
        login_queue,
        connections,
        billing,
        idle_timeout,
        ..
    } = options;
    ensure!(demo || !crate::identity::agent::present(), "agent credentials cannot open the local console");
    let state = if demo { None } else { Some(State::open()?) };
    let socket = TcpListener::bind(("127.0.0.1", port))?;
    let host = socket.local_addr()?.to_string();
    let (server, token) = session(host.clone(), state, &options)?;
    let server = Arc::new(server);
    server.snapshot()?;
    socket.set_nonblocking(true)?;
    if submit {
        eprintln!(
            "xt: anyone with this link can execute commands as you, access your files and manage leases. Keep it private."
        );
    }
    if pairing {
        eprintln!("xt: anyone with this link can use your keychain to change device trust. Keep it private.");
    }
    if billing {
        eprintln!(
            "xt: this private link can query billing accounts using configured credentials and update local spending estimates."
        );
    }
    if login_queue {
        eprintln!("xt: anyone with this link can install or remove your local login queue. Keep it private.");
    }
    if connections {
        eprintln!(
            "xt: this link also allows editing and disconnecting catalogue targets and running checks. These can run credential helpers, adapters and worker probes, install worker helpers and sync paired rosters."
        );
    }
    if onboard || connections {
        eprintln!(
            "xt: this link can sign in to providers, manage PATH shims, discover hosts and add targets, including programs that run as you. Share only with trusted administrators."
        );
    }
    if probes {
        eprintln!(
            "xt: this private link can run tool checks, connect to owned machines, install worker helpers and sync signed rosters using your keychain."
        );
    }
    if controls {
        eprintln!("xt: this private link can hold or resume targets and cancel live runs.");
    }
    if approvals {
        eprintln!("xt: this private link can approve spending. Keep it private.");
    }
    eprintln!("xt: open the private link below in this machine's browser. Ctrl-C ends the session.");
    println!("http://{host}/#{token}");
    std::io::stdout().flush()?;
    // The parent holds stdin open. EOF, input or a broken pipe ends
    // authority even when the tray crashes without running destructors.
    while signals.stop().is_none() {
        if let Some(expiry) = server.expiry.as_ref().filter(|e| e.expired(Instant::now())) {
            if expiry.idle_deadline().is_some_and(|at| at <= Instant::now()) {
                eprintln!("xt: this session ended after {}s without use.", idle_timeout.unwrap_or_default());
            } else {
                eprintln!("xt: this session reached its time limit.");
            }
            break;
        }
        if parent_stdin {
            let mut pipe = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
            // SAFETY: a single writable pollfd, retained only for this call.
            let result = unsafe { libc::poll(&mut pipe, 1, 0) };
            if result != 0 && !(result < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted)
            {
                break;
            }
        }
        if submit {
            server.workers.reap();
        }
        match socket.accept() {
            Ok((stream, _)) => {
                if Arc::strong_count(&server) > MAX_CONNECTIONS {
                    continue;
                }
                let api = server.clone();
                thread::Builder::new().name("xt-ui".into()).spawn(move || {
                    let _ = api.handle(stream);
                })?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(35)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(0)
}

fn revision<'a>(request: &httparse::Request<'_, 'a>) -> Option<&'a str> {
    let mut tags = request.headers.iter().filter(|h| h.name.eq_ignore_ascii_case("if-match"));
    let revision = tags
        .next()
        .and_then(|h| std::str::from_utf8(h.value).ok())
        .and_then(|s| s.strip_prefix('"')?.strip_suffix('"'))
        .filter(|r| r.len() == 64 && r.bytes().all(|b| b.is_ascii_hexdigit()));
    revision.filter(|_| tags.next().is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_moves_only_the_idle_deadline_and_the_lifetime_still_ends_the_session() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        assert!(Expiry::new(None, None, start).is_none());
        let expiry = Expiry::new(Some(600), Some(3600), start).unwrap();
        assert!(!expiry.expired(at(599)));
        assert!(expiry.expired(at(600)));
        expiry.touch(at(590));
        assert!(!expiry.expired(at(1189)));
        // A slow request that started earlier cannot pull the deadline back.
        expiry.touch(at(100));
        assert!(expiry.expired(at(1190)));
        let view = expiry.describe(at(1000));
        let now = crate::time::now_s();
        assert_eq!(view["idle_seconds"], 600);
        assert!((now + 189..=now + 190).contains(&view["idle_deadline"].as_u64().unwrap()));
        assert!((now + 2599..=now + 2600).contains(&view["deadline"].as_u64().unwrap()));
        for minute in 0..60 {
            expiry.touch(at(minute * 60));
        }
        assert!(!expiry.expired(at(3599)));
        assert!(expiry.expired(at(3600)), "constant use still ends at the lifetime");
        let capped = Expiry::new(None, Some(60), start).unwrap();
        assert!(capped.describe(start)["idle_deadline"].is_null());
        assert!(capped.expired(at(60)));
    }

    #[test]
    fn a_config_problem_shows_the_position_and_reason_but_not_the_file_or_its_folder() {
        let parse = toml::from_str::<toml::Value>("[a]\nkey = ghp_TOKENTEXT\n").unwrap_err();
        let view = problem(&anyhow::Error::new(parse).context(ConfigProblem));
        assert_eq!(view["kind"], "config");
        let message = view["message"].as_str().unwrap();
        assert!(message.starts_with("Line 2, column 7: "), "{message}");
        assert!(!message.contains("TOKENTEXT") && !message.contains('|'), "{message}");
        let path = crate::config::config_path();
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        let read = anyhow::anyhow!("Permission denied").context(format!("cannot read {}", path.display()));
        let view = problem(&read.context(ConfigProblem));
        assert_eq!(view["file"], file);
        assert_eq!(view["message"], format!("cannot read {file}: Permission denied"));
        let home = crate::config::home();
        if home.parent().is_some() {
            let nested = anyhow::anyhow!("bad helper {}/bin/tool", home.display()).context(ConfigProblem);
            assert_eq!(problem(&nested)["message"], "bad helper ~/bin/tool");
        }
        let long = anyhow::anyhow!("x".repeat(900)).context(ConfigProblem);
        assert_eq!(problem(&long)["message"].as_str().unwrap().chars().count(), 600);
        assert_eq!(problem(&anyhow::anyhow!("state unavailable")), json!({"version":1,"kind":"state"}));
    }
}
