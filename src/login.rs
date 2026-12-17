//! Provider login with browser PKCE or a piped token. The existing
//! CircleCI registration and token store are independent of profiles.

pub(crate) mod flow;
pub(crate) mod profile;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use ring::rand::SecureRandom;
use serde_json::{Value, json};

use crate::{
    signals::Signals,
    state::{State, write_atomic},
    time,
};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Name under [providers.NAME.login], or the built-in circleci
    provider: String,
    /// Local callback port for browser authorization
    #[arg(long)]
    port: Option<u16>,
    /// Import a single token from a pipe on a provider without browser authorization
    #[arg(long,conflicts_with_all=["status","forget"])]
    token_stdin: bool,
    /// Check local storage and expiry without contacting the provider
    #[arg(long, conflicts_with = "forget")]
    status: bool,
    /// Remove the local credential without revoking it at the provider
    #[arg(long)]
    forget: bool,
    /// Emit a machine-readable result for a configured provider
    #[arg(long)]
    json: bool,
    /// Built-in CircleCI only. Hand the token to this command on stdin
    #[arg(long, value_name = "COMMAND")]
    store: Option<String>,
    #[arg(long, hide = true)]
    oauth_url: Option<String>,
    #[arg(long, hide = true)]
    api_url: Option<String>,
    #[arg(long, hide = true)]
    browser: Option<String>,
}

fn input_token() -> Result<profile::Session> {
    use std::io::IsTerminal;
    anyhow::ensure!(!std::io::stdin().is_terminal(), "pipe one token on stdin");
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(16387));
    std::io::stdin().lock().take(16387).read_to_end(&mut bytes)?;
    let text = std::str::from_utf8(&bytes).context("invalid token encoding")?;
    let value = text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(text);
    profile::check_token(value)?;
    Ok(profile::Session { token: zeroize::Zeroizing::new(value.to_owned()), expires: None })
}

// Serialise the start of credential changes with admission. Hold only
// the provider fence during keychain I/O. No network or helper calls
// run with the global queue locked.
fn change(state: &State, bound: &profile::Binding, forget: bool) -> Result<crate::state::Lock> {
    let _queue = state.queue_lock()?;
    let guard = bound.fence(state)?.context("provider login change in progress")?;
    for m in state.runs()? {
        if m.is_live() && m.ci.as_ref().is_some_and(|c| c.provider == bound.provider) {
            // A dead owner can need a replacement credential to reconcile.
            anyhow::ensure!(
                !forget && state.owner_gone(&m.id)?,
                "provider has active or unsettled work, retain its credential until cleanup"
            );
        }
    }
    Ok(guard)
}

pub(crate) fn save(state: &State, bound: &profile::Binding, session: &profile::Session) -> Result<()> {
    let _guard = change(state, bound, false)?;
    bound.save(session)
}

pub(crate) fn run(args: Args, sig: &Signals) -> Result<i32> {
    use anyhow::ensure;
    if args.provider == "circleci" {
        ensure!(
            !args.status && !args.forget && !args.token_stdin && !args.json,
            "these options need a configured login profile"
        );
        return circleci(
            &State::open()?,
            &Login {
                port: args.port.unwrap_or(28711),
                store: args.store,
                browser: args.browser,
                oauth_url: args.oauth_url.unwrap_or_else(|| "https://app.circleci.com/oauth".to_owned()),
                api_url: args.api_url.unwrap_or_else(|| "https://circleci.com/api/v2".to_owned()),
            },
            sig,
        );
    }
    ensure!(
        args.store.is_none() && args.api_url.is_none() && args.oauth_url.is_none(),
        "configured logins take endpoints and storage from the provider profile"
    );
    let cfg = crate::config::Config::load()?;
    let bound = profile::configured(&cfg, &args.provider)?;
    let mut info = bound.summary();
    let mut expires = None;
    let status = if args.status {
        let entry = bound.inspect();
        expires = entry.expires();
        entry.status()
    } else {
        let state = State::open()?;
        let _guard =
            state.try_lock(&format!("login-{}.lock", args.provider))?.context("provider login already in progress")?;
        if args.forget {
            let _change = change(&state, bound, true)?;
            bound.remove()?;
            "forgotten"
        } else {
            let session = match (&bound.profile.oauth, args.token_stdin) {
                (Some(oauth), false) => oauth.authorize(args.port, args.browser.as_deref(), sig)?,
                (None, true) => input_token()?,
                (Some(_), true) => bail!("this provider uses browser sign-in"),
                (None, false) => bail!("pipe a token to xt login {} --token-stdin", args.provider),
            };
            crate::proc::check(None)?;
            let current = crate::config::Config::load()?;
            ensure!(
                profile::configured(&current, &args.provider)?.same(bound),
                "provider changed during login, try again"
            );
            save(&state, bound, &session)?;
            expires = session.expires;
            "stored"
        }
    };
    info["status"] = json!(status);
    info["expires_at"] = json!(expires);
    if args.json {
        println!("{}", serde_json::to_string(&info)?);
    } else {
        println!("{} login {status}", args.provider);
        if let Some(end) = expires {
            let (y, m, d, h, min, ..) = time::civil(end);
            let label = if status == "expired" { "Expired" } else { "Expires" };
            println!("{label} {y}-{m:02}-{d:02} at {h:02}:{min:02} UTC");
        }
    }
    Ok(i32::from(matches!(status, "unavailable" | "expired")))
}

pub struct Login {
    pub port: u16,
    pub store: Option<String>,
    pub oauth_url: String,
    pub api_url: String,
    pub browser: Option<String>,
}

const SERVICE: &str = "crosstown";
const ACCOUNT: &str = "circleci";

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(Duration::from_secs(60)))
        .user_agent("crosstown")
        .build()
        .into()
}

fn random_string(len: usize) -> Result<String> {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let rng = ring::rand::SystemRandom::new();
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        rng.fill(&mut buf).map_err(|_| anyhow::anyhow!("no randomness from the system"))?;
        // 248 is the largest multiple of 62 below 256, so every letter is as likely.
        out.extend(buf.iter().filter(|b| **b < 248).map(|b| ABC[(*b % 62) as usize] as char).take(len - out.len()));
    }
    Ok(out)
}

pub(crate) fn base64url(data: &[u8]) -> String {
    crate::kind::base64_encode(data).replace('+', "-").replace('/', "_").trim_end_matches('=').to_string()
}

/// Percent-encode all but the unreserved characters.
fn pct(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn unpct(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(h), Some(l)) => out.push((h * 16 + l) as u8),
                    _ => out.extend_from_slice(&bytes[i..i + 3]),
                }
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The client id CircleCI gave xt for this redirect URI, registering once.
fn client_id(state: &State, oauth: &str, redirect: &str) -> Result<String> {
    let path = state.root.join("circleci-client.json");
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(v) = serde_json::from_str::<Value>(&text)
        && v["redirect_uri"] == redirect
        && v["oauth_url"] == oauth
        && let Some(id) = v["client_id"].as_str()
    {
        return Ok(id.to_string());
    }
    let mut resp = agent()
        .post(format!("{oauth}/register"))
        .send_json(json!({
            "client_name": "crosstown",
            "redirect_uris": [redirect],
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
        }))
        .context("can't reach CircleCI to register")?;
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json().unwrap_or_default();
    let id = body["client_id"].as_str().filter(|_| (200..300).contains(&status));
    let Some(id) = id else { bail!("CircleCI refused to register xt ({status})") };
    write_atomic(&path, json!({"client_id": id, "redirect_uri": redirect, "oauth_url": oauth}).to_string().as_bytes())?;
    Ok(id.to_string())
}

pub(crate) fn open_browser(browser: Option<&str>, url: &str) {
    let opener = browser.unwrap_or(if cfg!(target_os = "macos") { "open" } else { "xdg-open" });
    // Not waited for: `open` returns at once, and a test's stand-in may not.
    let _ = Command::new(opener).arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

fn reply(stream: &mut TcpStream, status: &str, text: &str) {
    let body = format!("<!doctype html><title>crosstown</title><p style=\"font-family:sans-serif\">{text}</p>");
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Read a request up to the end of its headers, however the bytes arrive:
/// 16 KB and five seconds at most.
fn read_head(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let end = Instant::now() + Duration::from_secs(5);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    while Instant::now() < end && buf.len() < 16 * 1024 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Wait for the browser to come back to the redirect URI with a code.
fn wait_for_code(listener: &TcpListener, expect_state: &str, stopped: impl Fn() -> bool) -> Result<String> {
    listener.set_nonblocking(true)?;
    let end = Instant::now() + Duration::from_secs(300);
    while Instant::now() < end {
        if stopped() {
            bail!("stopped before signing in");
        }
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        stream.set_nonblocking(false)?;
        let head = read_head(&mut stream);
        let mut request = head.lines().next().unwrap_or("").split_whitespace();
        let target = if request.next() == Some("GET") { request.next().unwrap_or("") } else { "" };
        let Some(query) = target.strip_prefix("/callback?") else {
            reply(&mut stream, "404 Not Found", "Not here.");
            continue;
        };
        let params: Vec<(String, String)> =
            query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (unpct(k), unpct(v))).collect();
        let get = |k: &str| params.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        // Someone else's (or a stale tab's) callback: say so and keep waiting for ours.
        if get("state").as_deref() != Some(expect_state)
            || ["state", "code", "error"].iter().any(|k| params.iter().filter(|(key, _)| key == k).count() > 1)
            || (get("code").is_some() && get("error").is_some())
        {
            reply(&mut stream, "400 Bad Request", "This sign-in isn't the one xt is waiting for.");
            continue;
        }
        if let Some(err) = get("error") {
            reply(&mut stream, "200 OK", "Sign-in declined. You can close this tab.");
            let reason = if err == "access_denied" { "access_denied" } else { "provider refused authorization" };
            bail!("provider didn't sign you in: {reason}");
        }
        match get("code").filter(|v| !v.is_empty() && !v.contains(char::is_control)) {
            Some(code) => {
                reply(&mut stream, "200 OK", "Authorization received. Return to xt to check the result.");
                return Ok(code);
            }
            None => reply(&mut stream, "400 Bad Request", "No code came back. Run xt login again."),
        }
    }
    bail!("no sign-in within five minutes")
}

fn token_is_plain(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

/// The command a target names to read the token back from the default store.
pub fn read_back_command() -> String {
    if cfg!(target_os = "macos") {
        format!("security find-generic-password -s {SERVICE} -a {ACCOUNT} -w")
    } else {
        format!("secret-tool lookup service {SERVICE} account {ACCOUNT}")
    }
}

fn pipe_to(mut cmd: Command, input: &str) -> Result<()> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    child.stdin.take().context("no stdin")?.write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("credential storage failed ({})", out.status);
    }
    Ok(())
}

fn store(token: &str, custom: Option<&str>) -> Result<String> {
    if let Some(cmd) = custom {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd);
        pipe_to(c, token).with_context(|| format!("`{cmd}` didn't take the token"))?;
        return Ok(format!("handed to `{cmd}`"));
    }
    if !token_is_plain(token) {
        bail!("CircleCI's token has characters xt won't pass to the keychain; use --store");
    }
    if cfg!(target_os = "macos") {
        // `security -i` reads its commands from stdin, which keeps the token off any command line.
        let mut c = Command::new("security");
        c.arg("-i");
        pipe_to(c, &format!("add-generic-password -U -s {SERVICE} -a {ACCOUNT} -l {SERVICE}-{ACCOUNT} -w {token}\n"))
            .context("the Keychain didn't take the token")?;
    } else {
        let mut c = Command::new("secret-tool");
        c.args(["store", "--label", "crosstown circleci", "service", SERVICE, "account", ACCOUNT]);
        pipe_to(c, token).context("libsecret (secret-tool) didn't take the token")?;
    }
    let back = Command::new("sh").arg("-c").arg(read_back_command()).output()?;
    if String::from_utf8_lossy(&back.stdout).trim() != token {
        bail!("the token didn't read back from the store");
    }
    Ok(if cfg!(target_os = "macos") { "in the Keychain".into() } else { "in libsecret".into() })
}

pub fn circleci(state: &State, opts: &Login, sig: &Signals) -> Result<i32> {
    let listener = TcpListener::bind(("127.0.0.1", opts.port))
        .with_context(|| format!("can't listen on 127.0.0.1:{} for the sign-in (try --port)", opts.port))?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let oauth = opts.oauth_url.trim_end_matches('/');
    let client = client_id(state, oauth, &redirect)?;
    let verifier = random_string(64)?;
    let challenge = base64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
    let expect_state = random_string(32)?;
    let url = format!(
        "{oauth}/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={challenge}&code_challenge_method=S256&state={expect_state}",
        pct(&client),
        pct(&redirect)
    );
    eprintln!("xt: opening CircleCI in your browser to sign in. If it doesn't open, go to:\n  {url}");
    open_browser(opts.browser.as_deref(), &url);
    let code = wait_for_code(&listener, &expect_state, || sig.stop().is_some())?;

    let mut resp = agent()
        .post(format!("{oauth}/token"))
        .send_form([
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("client_id", client.as_str()),
            ("redirect_uri", redirect.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .context("can't reach CircleCI for the token")?;
    let status = resp.status().as_u16();
    let body: Value = resp.body_mut().read_json().unwrap_or_default();
    let Some(token) = body["access_token"].as_str().filter(|_| status == 200).map(String::from) else {
        bail!("CircleCI didn't give a token ({status})");
    };
    let lasts = body["expires_in"].as_u64().unwrap_or(90 * 86400);

    let mut me = agent()
        .get(format!("{}/me", opts.api_url.trim_end_matches('/')))
        .header("Circle-Token", &token)
        .call()
        .context("can't reach CircleCI's API")?;
    let me_status = me.status().as_u16();
    let me: Value = me.body_mut().read_json().unwrap_or_default();
    if me_status != 200 {
        bail!("CircleCI's API refused the new token ({me_status})");
    }

    let where_kept = store(&token, opts.store.as_deref())?;
    let (y, m, d, ..) = time::civil(time::now_s().checked_add(lasts).context("invalid token lifetime")?);
    eprintln!(
        "xt: signed in to CircleCI as {}; the token lasts until {y}-{m:02}-{d:02} and is {where_kept}.",
        me["login"].as_str().unwrap_or("?")
    );
    if opts.store.is_none() {
        eprintln!("xt: a circleci target reads it with:\n  token_command = \"{}\"", read_back_command());
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_the_rfc_example() {
        // RFC 7636, appendix B.
        let v = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let c = base64url(ring::digest::digest(&ring::digest::SHA256, v.as_bytes()).as_ref());
        assert_eq!(c, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn random_strings_are_letters_and_digits() {
        let s = random_string(64).unwrap();
        assert_eq!(s.len(), 64);
        assert!(s.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(s, random_string(64).unwrap());
    }

    #[test]
    fn percent_coding_round_trips() {
        let s = "http://127.0.0.1:28711/callback?a=b c";
        assert_eq!(unpct(&pct(s)), s);
        assert_eq!(pct("a b/c"), "a%20b%2Fc");
        assert_eq!(unpct("x%2"), "x%2");
    }
}
