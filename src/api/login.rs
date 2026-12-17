//! The browser sees a one-use authorization link and the outcome. Tokens,
//! verifier and callback stay in the console process. Never read the vault
//! from a snapshot, event stream or setup preview.
use super::{Server, error, response, revision};
use crate::{config::Config, identity, login, signals, state::State};
use anyhow::{Context, Result, ensure};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::TcpStream,
    sync::{Arc, Mutex},
    thread,
};

#[derive(Default)]
pub(super) struct SignIn {
    active: Mutex<Option<Attempt>>,
    // Session only. Polling a dashboard never opens the local vault.
    checks: Mutex<BTreeMap<String, Observation>>,
}

struct Observation {
    revision: String,
    checked_at: u64,
    entry: login::profile::Stored,
}

impl Observation {
    fn new(revision: String, entry: login::profile::Stored) -> Self {
        Self { revision, checked_at: crate::time::now_s(), entry }
    }
}

struct Attempt {
    tag: String,
    target: String,
    number: String,
    stage: &'static str,
    expires: Option<u64>,
}

fn tag(key: &hmac::Key, raw: &str, name: &str) -> String {
    let mut mac = hmac::Context::with_key(key);
    mac.update(b"crosstown/console/provider-login/v1\0");
    mac.update(name.as_bytes());
    mac.update(&[0]);
    mac.update(raw.as_bytes());
    identity::hex(mac.sign().as_ref())
}

impl Server {
    pub(super) fn login_reviews(&self, snapshot: &mut Value, cfg: &Config, raw: &str) -> Result<()> {
        let Some(key) = &self.onboarding else { return Ok(()) };
        let mut attempt = self.sign_in.active.lock().ok().context("login unavailable")?;
        if let Some(a) = attempt.as_mut()
            && a.stage == "waiting"
            && a.tag != tag(key, raw, &a.target)
        {
            a.stage = "cancelled";
        }
        let mut checks = self.sign_in.checks.lock().ok().context("login unavailable")?;
        checks.retain(|provider, c| c.revision == tag(key, raw, provider));
        for row in snapshot["targets"].as_array_mut().context("invalid targets")? {
            let name = row["name"].as_str().context("target missing")?;
            let Some(bound) = &cfg.target(name)?.login else { continue };
            if bound.profile.helper.is_some() && !self.submit {
                continue;
            }
            let revision = tag(key, raw, name);
            let item = &mut row["login"];
            item["revision"] = json!(revision);
            if let Some(check) = checks.get(&bound.provider) {
                item["last_check"] = json!({"status":check.entry.status(),"checked_at":check.checked_at,"expires_at":check.entry.expires()});
            }
            if let Some(oauth) = &bound.profile.oauth {
                item["authorize_url"] = json!(oauth.authorize_url);
                item["token_url"] = json!(oauth.token_url);
                item["scopes"] = json!(oauth.scopes);
            }
            if let Some(a) = attempt.as_ref().filter(|a| a.tag == revision) {
                item["attempt"] = json!({"id":a.number,"stage":a.stage,"expires_at":a.expires});
            }
        }
        Ok(())
    }

    pub(super) fn provider_login(
        &self,
        socket: &mut TcpStream,
        state: &State,
        name: &str,
        action: &str,
        req: &httparse::Request<'_, '_>,
    ) -> Result<()> {
        let Some(key) = self.onboarding.as_ref() else { return error(socket, "403 Forbidden") };
        let Some(expected) = revision(req) else { return error(socket, "428 Precondition Required") };
        let result = self.with_config(|cfg, raw| {
            let Some(bound) = cfg.targets.get(name).and_then(|t| t.login.as_ref()) else {
                return Ok(Err("404 Not Found"));
            };
            if bound.profile.helper.is_some() && !self.submit {
                return Ok(Err("403 Forbidden"));
            }
            let review = tag(key, raw, name);
            if action == "cancel-login" {
                let mut active = self.sign_in.active.lock().ok().context("login unavailable")?;
                let Some(a) =
                    active.as_mut().filter(|a| a.number == expected && a.tag == review && a.stage == "waiting")
                else {
                    return Ok(Err("409 Conflict"));
                };
                a.stage = "cancelled";
                return Ok(Ok(json!({"version":1,"target":name,"status":"cancelled"})));
            }
            if review != expected {
                return Ok(Err("409 Conflict"));
            }
            let Some(guard) = state.try_lock(&format!("login-{}.lock", bound.provider))? else {
                return Ok(Err("409 Conflict"));
            };
            if action == "check-login" {
                let observed = Observation::new(tag(key, raw, &bound.provider), bound.inspect());
                let reply =
                    json!({"version":1,"target":name,"status":observed.entry.status(),"expires_at":observed.entry.expires()});
                self.sign_in.checks.lock().ok().context("login unavailable")?.insert(bound.provider.clone(), observed);
                return Ok(Ok(reply));
            }
            let Some(oauth) = bound.profile.oauth.as_ref() else { return Ok(Err("403 Forbidden")) };
            let mut active = self.sign_in.active.lock().ok().context("login unavailable")?;
            if active.as_ref().is_some_and(|a| matches!(a.stage, "waiting" | "saving")) {
                return Ok(Err("409 Conflict"));
            }
            let pending = oauth.start(None)?;
            let mut random = [0; 32];
            SystemRandom::new().fill(&mut random).map_err(|_| anyhow::anyhow!("login unavailable"))?;
            let number = identity::hex(&random);
            let reply = json!({"version":1,"target":name,"attempt":number,"url":pending.url});
            let result = Arc::clone(&self.sign_in);
            let root = state.root.clone();
            let provider_revision = tag(key, raw, &bound.provider);
            let bound = bound.clone();
            let original = ring::digest::digest(&ring::digest::SHA256, raw.as_bytes());
            let id = number.clone();
            thread::Builder::new().name("provider-login".into()).spawn(move || {
                let _guard = guard;
                let stopped = || {
                    signals::stopping()
                        || result
                            .active
                            .lock()
                            .ok()
                            .is_none_or(|a| !a.as_ref().is_some_and(|a| a.number == id && a.stage == "waiting"))
                };
                let finish = || -> Result<Option<u64>> {
                    let session = bound.profile.oauth.as_ref().context("no OAuth profile")?.finish(pending, stopped)?;
                    {
                        let mut login = result.active.lock().ok().context("login unavailable")?;
                        let attempt = login
                            .as_mut()
                            .filter(|a| a.number == id && a.stage == "waiting")
                            .context("login cancelled")?;
                        attempt.stage = "saving";
                    }
                    crate::onboard::with_config(true, |cfg, raw| {
                        ensure!(
                            ring::digest::digest(&ring::digest::SHA256, raw.as_bytes()).as_ref() == original.as_ref()
                                && login::profile::configured(cfg, &bound.provider)?.same(&bound),
                            "configuration changed"
                        );
                        crate::proc::check(None)?;
                        login::save(&State { root }, &bound, &session)
                    })?;
                    Ok(session.expires)
                };
                let outcome = finish();
                if let Ok(mut login) = result.active.lock()
                    && let Some(a) = login.as_mut().filter(|a| a.number == id && a.stage != "cancelled")
                {
                    a.stage = if outcome.is_ok() { "stored" } else { "failed" };
                    a.expires = outcome.ok().flatten();
                    if let Ok(mut checks) = result.checks.lock() {
                        if a.stage == "stored" {
                            checks.insert(bound.provider.clone(), Observation::new(provider_revision, login::profile::Stored::Present(a.expires)));
                        } else {
                            checks.remove(&bound.provider);
                        }
                    }
                }
            })?;
            *active = Some(Attempt { target: name.to_owned(), tag: review, number, stage: "waiting", expires: None });
            Ok(Ok(reply))
        });
        if let Ok(mut cache) = self.cached.lock() {
            *cache = None;
        }
        match result {
            Ok(Ok(data)) => response(socket, "200 OK", "application/json", Some(&data.to_string())),
            Ok(Err(status)) => error(socket, status),
            Err(_) => error(socket, "503 Service Unavailable"),
        }
    }
}
