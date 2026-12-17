//! Connection tests reuse the exact reviewed destination. Only sanitized,
//! connector-defined descriptions and a dated outcome reach HTTP clients.
use super::{Server, error, probe, response, revision};
use crate::{
    config::Config,
    identity::Authority,
    onboard::{
        health::{self, Destination},
        manage,
    },
    state::State,
};
use anyhow::{Context, Result};
use ring::{digest, hmac};
use serde_json::{Value, json};
use std::net::TcpStream;
use subtle::ConstantTimeEq;

fn tag(key: &hmac::Key, raw: &str, d: &Destination<'_>, roster: &Value) -> Option<String> {
    let mut hash = digest::Context::new(&digest::SHA256);
    hash.update(raw.as_bytes());
    hash.update(&d.generation.to_be_bytes());
    probe::review(key, &hash.finish(), d.name, d.target, roster)
}

fn app_review(key: &hmac::Key, raw: &str, name: &str) -> String {
    let mut mac = hmac::Context::with_key(key);
    mac.update(b"crosstown/project-app/v1\0");
    mac.update(name.as_bytes());
    mac.update(&[0]);
    mac.update(raw.as_bytes());
    crate::identity::hex(mac.sign().as_ref())
}

impl Server {
    pub(super) fn app_installation(
        &self,
        socket: &mut TcpStream,
        name: &str,
        req: &httparse::Request<'_, '_>,
    ) -> Result<()> {
        let Some(key) = &self.connections else { return error(socket, "403 Forbidden") };
        let Some(expected) = revision(req) else { return error(socket, "428 Precondition Required") };
        let result = self.with_config(|cfg, raw| {
            let tag = app_review(key, raw, name);
            if !bool::from(tag.as_bytes().ct_eq(expected.as_bytes())) {
                return Ok(Err("409 Conflict"));
            }
            if manage::describe(key, cfg, &toml::from_str(raw)?, raw, name).is_none()
                || cfg.target(name)?.github_app.is_none()
            {
                return Ok(Err("403 Forbidden"));
            }
            let slug = crate::kind::github_app::installation_slug(cfg.target(name)?)?;
            Ok(Ok(json!({"version":1,"target":name,"slug":slug})))
        });
        match result {
            Ok(Ok(reply)) => response(socket, "200 OK", "application/json", Some(&reply.to_string())),
            Ok(Err(status)) => error(socket, status),
            Err(_) => error(socket, "503 Service Unavailable"),
        }
    }

    pub(super) fn connection_reviews(
        &self,
        snapshot: &mut Value,
        cfg: &Config,
        state: &State,
        raw: &str,
    ) -> Result<()> {
        let table = toml::from_str(raw)?;
        let roster = snapshot["roster"].clone();
        for t in snapshot["targets"].as_array_mut().context("invalid targets")? {
            let name = t["name"].as_str().context("missing target name")?.to_owned();
            let d = Destination::new(cfg, &table, state, &name)?;
            if let Some(overflow) = crate::shims::policy::summary(cfg, &name) {
                t["overflow"] = overflow;
            }
            if let Some(last) = d.last() {
                t["last_check"] = last;
            }
            let Some(key) = &self.connections else { continue };
            if let Some(saved) = manage::describe(key, cfg, &table, raw, &name) {
                if d.target.github_app.is_some() {
                    t["app_review"] = app_review(key, raw, &name).into();
                }
                t["management"] = saved;
            }
            let Some(revision) = tag(key, raw, &d, &roster) else { continue };
            let target = d.target;
            let origin = target
                .api_url
                .as_ref()
                .and_then(|url| url::Url::parse(url).ok())
                .map(|url| url.origin().ascii_serialization());
            t["connection_test"] = json!({"revision":revision,"scope":target.connector().connection_scope(),
                "origin":origin,"host":target.host,"port":target.port,"work_dir":target.work_dir,
                "fallbacks":target.fallbacks,"inventory":target.shares_host_resources() || target.owned_worker()});
        }
        if self.connections.is_some() && snapshot["spending"].is_object() {
            snapshot["manage_requests"] = json!(manage::requests(state, cfg, raw, &table)?);
            snapshot["check_requests"] = json!(health::requested(state, cfg, &table)?);
        }
        Ok(())
    }

    pub(super) fn test_connection(
        &self,
        socket: &mut TcpStream,
        state: &State,
        name: &str,
        request: &httparse::Request<'_, '_>,
    ) -> Result<()> {
        let Some(key) = &self.connections else { return error(socket, "403 Forbidden") };
        if !crate::config::valid_name(name) || matches!(name, "." | "..") {
            return error(socket, "404 Not Found");
        }
        let Some(expected) = revision(request) else { return error(socket, "428 Precondition Required") };
        let Some(_lock) = state.try_lock(&format!("checked-{name}.lock"))? else {
            return error(socket, "409 Conflict");
        };
        let result = self.with_config(|cfg, raw| {
            if !cfg.targets.contains_key(name) {
                return Ok(Err("404 Not Found"));
            }
            let d = Destination::new(cfg, &toml::from_str(raw)?, state, name)?;
            let roster = Authority::open(state)?.device_status();
            let Some(actual) = tag(key, raw, &d, &roster) else {
                return Ok(Err("409 Conflict"));
            };
            if !bool::from(actual.as_bytes().ct_eq(expected.as_bytes())) {
                return Ok(Err("409 Conflict"));
            }
            Ok(Ok(d.run(cfg, state)?))
        });
        match result {
            Ok(Ok(receipt)) => {
                if let Ok(mut cache) = self.cached.lock() {
                    *cache = None;
                }
                response(socket, "200 OK", "application/json", Some(&receipt.to_string()))
            }
            Ok(Err(status)) => error(socket, status),
            Err(_) => error(socket, "503 Service Unavailable"),
        }
    }
}
