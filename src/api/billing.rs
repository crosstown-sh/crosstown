//! Explicit billing reads. A review grants one request for the exact
//! configured account. Never pass a caller-provided destination to a connector.
use super::{Server, error, response, revision};
use crate::{billing, config::Config, identity, ops, state::State, time};
use anyhow::{Context, Result};
use ring::{digest, hmac};
use serde_json::{Value, json};
use std::{
    net::TcpStream,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use subtle::ConstantTimeEq;

pub(super) struct Reviews {
    key: hmac::Key,
    sequence: AtomicU64,
    active: Mutex<()>,
}

impl Reviews {
    pub(super) fn new(key: hmac::Key) -> Self {
        Self { key, sequence: AtomicU64::new(0), active: Mutex::new(()) }
    }

    fn tag(&self, config: &digest::Digest, name: &str, month: &str) -> String {
        let mut mac = hmac::Context::with_key(&self.key);
        mac.update(config.as_ref());
        mac.update(&self.sequence.load(Ordering::Relaxed).to_be_bytes());
        mac.update(month.as_bytes());
        mac.update(name.as_bytes());
        identity::hex(mac.sign().as_ref())
    }

    pub(super) fn describe(&self, snapshot: &mut Value, cfg: &Config, raw: &str) -> Result<()> {
        if !snapshot["spending"].is_object() {
            return Ok(());
        }
        let config = digest::digest(&digest::SHA256, raw.as_bytes());
        let month = snapshot["month"].as_str().context("missing spending month")?.to_owned();
        for row in snapshot["targets"].as_array_mut().context("invalid targets")? {
            let name = row["name"].as_str().context("missing target")?;
            let t = cfg.target(name)?;
            let Some((pool, source)) = billing::reconciliation(cfg, t, name) else { continue };
            // A custom URL may contain a private path or query. Expose the
            // origin only. Identify the account by a short digest.
            let origin = match &t.api_url {
                Some(api) => Some(url::Url::parse(api)?.origin().ascii_serialization()),
                None => None,
            };
            let account = t.tenancy.as_ref().or(t.billing.as_ref()).context("missing billing account")?;
            let fingerprint = identity::hex(digest::digest(&digest::SHA256, account.as_bytes()).as_ref());
            row["billing_review"] = json!({
                "revision":self.tag(&config,name,&month), "pool":pool, "source":source,
                "account":&fingerprint[..12], "origin":origin, "month":month
            });
        }
        Ok(())
    }
}

impl Server {
    pub(super) fn refresh_usage(
        &self,
        socket: &mut TcpStream,
        state: &State,
        name: &str,
        request: &httparse::Request<'_, '_>,
    ) -> Result<()> {
        let Some(review) = &self.billing else { return error(socket, "403 Forbidden") };
        if !crate::config::valid_name(name) || matches!(name, "." | "..") {
            return error(socket, "404 Not Found");
        }
        let Some(expected) = revision(request) else { return error(socket, "428 Precondition Required") };
        let Ok(_guard) = review.active.try_lock() else { return error(socket, "409 Conflict") };
        let result = self.with_config(|cfg, raw| {
            let Some((name, t)) = cfg.targets.get_key_value(name) else { return Ok(Err("404 Not Found")) };
            let Some((pool, _)) = billing::reconciliation(cfg, t, name) else { return Ok(Err("403 Forbidden")) };
            let config = digest::digest(&digest::SHA256, raw.as_bytes());
            let month = time::month(time::now_s());
            let tag = review.tag(&config, name, &month);
            if !bool::from(tag.as_bytes().ct_eq(expected.as_bytes())) {
                return Ok(Err("409 Conflict"));
            }
            // No snapshot or queue lock is held across the provider call.
            // Consume the review even if credentials or the connection fail.
            identity::Authority::open(state)?;
            let outcome = ops::refresh_usage(cfg, state, name, false);
            review.sequence.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut cache) = self.cached.lock() {
                *cache = None;
            }
            let (report, current) = outcome?;
            Ok(Ok(json!({"version":1,"target":name,"pool":pool,"month":report.month,"current":current})))
        });
        match result {
            Ok(Ok(receipt)) => response(socket, "200 OK", "application/json", Some(&receipt.to_string())),
            Ok(Err(status)) => error(socket, status),
            Err(_) => error(socket, "503 Service Unavailable"),
        }
    }
}
