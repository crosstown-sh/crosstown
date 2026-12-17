//! Session-scoped inventory refresh for owned machines. A review grants no
//! access to rentals, executors, commands, or arbitrary addresses.
use super::{Server, error, response, revision};
use crate::{
    config::{Config, Target},
    identity, ops,
    state::State,
};
use anyhow::{Context, Result};
use ring::{digest, hmac};
use serde_json::{Value, json};
use std::net::TcpStream;

fn eligible(t: &Target) -> bool {
    let caps = t.connector().capabilities(t);
    t.is_own()
        && (t.shares_host_resources() || t.owned_worker())
        && caps.profile.trust == "own"
        && caps.has("resources")
        && (caps.has("software") || t.pinned_guest())
}

pub(super) fn review(
    key: &hmac::Key,
    config: &digest::Digest,
    name: &str,
    t: &Target,
    roster: &Value,
) -> Option<String> {
    let mut mac = hmac::Context::with_key(key);
    mac.update(config.as_ref());
    mac.update(name.as_bytes());
    if let Some(device) = &t.worker_device {
        if roster["status"] != "trusted" || !roster["devices"].as_array()?.iter().any(|k| k == device) {
            return None;
        }
        mac.update(&serde_json::to_vec(&(&roster["admin"], &roster["device"], &roster["revision"])).ok()?);
    }
    Some(identity::hex(mac.sign().as_ref()))
}

pub(super) fn reviews(snapshot: &mut Value, cfg: &Config, raw: &str, key: &hmac::Key) -> Result<()> {
    let config = digest::digest(&digest::SHA256, raw.as_bytes());
    let roster = snapshot["roster"].clone();
    for row in snapshot["targets"].as_array_mut().context("invalid targets")? {
        let name = row["name"].as_str().context("unknown target")?;
        let t = cfg.target(name)?;
        if eligible(t)
            && let Some(tag) = review(key, &config, name, t, &roster)
        {
            row["probe"] = json!({"revision":tag, "host":t.host, "port":t.port, "work_dir":t.work_dir});
            if let Some(fallbacks) = &t.fallbacks {
                row["probe"]["fallbacks"] = json!(fallbacks);
            }
        }
    }
    Ok(())
}

impl Server {
    pub(super) fn probe(
        &self,
        socket: &mut TcpStream,
        state: &State,
        name: &str,
        request: &httparse::Request<'_, '_>,
    ) -> Result<()> {
        let Some(key) = &self.probes else { return error(socket, "403 Forbidden") };
        if !crate::config::valid_name(name) || matches!(name, "." | "..") {
            return error(socket, "404 Not Found");
        }
        let Some(expected) = revision(request) else { return error(socket, "428 Precondition Required") };
        let result = self.with_config(|cfg, raw| {
            let Ok(t) = cfg.target(name) else { return Ok(Err("404 Not Found")) };
            if !eligible(t) {
                return Ok(Err("403 Forbidden"));
            }
            let Some(_lock) = state.try_lock(&format!("capacity/{name}.lock"))? else {
                return Ok(Err("409 Conflict"));
            };
            let roster =
                if t.worker_device.is_some() { identity::Authority::open(state)?.device_status() } else { Value::Null };
            let config = digest::digest(&digest::SHA256, raw.as_bytes());
            if review(key, &config, name, t, &roster).as_deref() != Some(expected) {
                return Ok(Err("409 Conflict"));
            }
            let result = ops::inspect(cfg, state, name);
            // A roster sync may have succeeded even if inventory failed.
            if let Ok(mut cache) = self.cached.lock() {
                *cache = None;
            }
            // Neither tool output nor transport diagnostics belong in an HTTP error.
            Ok(result
                .map(|reading| {
                    json!({
                        "version":1, "target":name, "sampled_at":reading.sampled_at,
                        "roster_revision":reading.worker_queue.and_then(|q| q.roster_revision)
                    })
                })
                .map_err(|_| "502 Bad Gateway"))
        });
        match result {
            Ok(Ok(receipt)) => response(socket, "200 OK", "application/json", Some(&receipt.to_string())),
            Ok(Err(status)) => error(socket, status),
            Err(_) => error(socket, "503 Service Unavailable"),
        }
    }
}
