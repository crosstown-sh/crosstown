//! Public-client authorization code exchange. Only an access token is retained.
use super::{
    agent, base64url, open_browser, pct,
    profile::{Session, check_token},
    random_string, wait_for_code,
};
use crate::{signals::Signals, time};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::net::TcpListener;
use zeroize::Zeroizing;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OAuth {
    pub(crate) port: Option<u16>,
    pub(crate) client_id: String,
    pub(crate) authorize_url: String,
    pub(crate) token_url: String,
    #[serde(default)]
    pub(crate) scopes: Vec<String>,
}

fn endpoint(s: &str) -> Result<bool> {
    let url = url::Url::parse(s).context("invalid provider sign-in endpoint")?;
    let local = url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some_and(|p| p > 0);
    ensure!(
        (url.scheme() == "https" || local)
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && !s.contains(['\\', '@'])
            && !s.contains(char::is_whitespace)
            && s == url.as_str(),
        "login endpoints must be canonical HTTPS URLs without credentials, query or fragment"
    );
    Ok(local)
}

#[derive(Deserialize)]
struct Reply {
    access_token: String,
    token_type: String,
    expires_in: Option<u64>,
}

pub(crate) struct Pending {
    pub url: String,
    listener: TcpListener,
    verifier: Zeroizing<String>,
    state: String,
    redirect: String,
}

impl OAuth {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            endpoint(&self.authorize_url)? == endpoint(&self.token_url)?,
            "login endpoints must use the same transport"
        );
        ensure!(
            (1..=512).contains(&self.client_id.len()) && self.client_id.bytes().all(|b| b.is_ascii_graphic()),
            "invalid OAuth client_id"
        );
        ensure!(
            self.scopes.len() <= 64
                && self.scopes.iter().all(|s| (1..=128).contains(&s.len())
                    && s.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))),
            "invalid OAuth scopes"
        );
        Ok(())
    }

    pub fn authorize(&self, port: Option<u16>, browser: Option<&str>, sig: &Signals) -> Result<Session> {
        let pending = self.start(port)?;
        eprintln!("xt: opening the provider sign-in page. If needed, open\n  {}", pending.url);
        open_browser(browser, &pending.url);
        self.finish(pending, || sig.stop().is_some())
    }

    pub(crate) fn start(&self, port: Option<u16>) -> Result<Pending> {
        let port = port.or(self.port).unwrap_or(28711);
        self.validate()?;
        let listener =
            TcpListener::bind(("127.0.0.1", port)).context("cannot listen for browser sign-in, try --port")?;
        let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr()?.port());
        let verifier = Zeroizing::new(random_string(64)?);
        let challenge = base64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
        let state = random_string(32)?;
        let mut url = format!(
            "{}?response_type=code&client_id={}&redirect_uri={}&code_challenge={challenge}&code_challenge_method=S256&state={state}",
            self.authorize_url,
            pct(&self.client_id),
            pct(&redirect)
        );
        if !self.scopes.is_empty() {
            url.push_str("&scope=");
            url.push_str(&pct(&self.scopes.join(" ")));
        }
        Ok(Pending { url, listener, verifier, state, redirect })
    }

    pub(crate) fn finish(&self, pending: Pending, stopped: impl Fn() -> bool) -> Result<Session> {
        let Pending { listener, verifier, state, redirect, .. } = pending;
        let code = Zeroizing::new(wait_for_code(&listener, &state, &stopped)?);
        ensure!(!stopped(), "sign-in stopped");
        drop(listener);
        crate::proc::check(None)?;
        let start = time::now_s();
        let mut resp = agent()
            .post(&self.token_url)
            .header("Accept", "application/json")
            .send_form([
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("client_id", self.client_id.as_str()),
                ("redirect_uri", redirect.as_str()),
                ("code_verifier", verifier.as_str()),
            ])
            .map_err(|_| anyhow::anyhow!("provider token exchange failed"))?;
        ensure!(resp.status().as_u16() == 200, "provider refused token exchange ({})", resp.status().as_u16());
        let reply: Reply = resp
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_json()
            .map_err(|_| anyhow::anyhow!("invalid token response"))?;
        let token = Zeroizing::new(reply.access_token);
        ensure!(reply.token_type.eq_ignore_ascii_case("Bearer"), "provider did not return a bearer token");
        check_token(&token)?;
        let expires = reply
            .expires_in
            .map(|seconds| {
                start.checked_add(seconds).filter(|n| *n <= 253_402_300_799).context("invalid token lifetime")
            })
            .transpose()?;
        ensure!(expires.is_none_or(|n| n > time::now_s()), "expired access token");
        Ok(Session { token, expires })
    }
}
