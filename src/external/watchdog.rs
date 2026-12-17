//! The local key exists only while the renter is alive. The image gets
//! a verification key and absolute bounds, never the signing key.
mod service;

use super::{Claim, Spec};
use crate::{config::Target, duration, identity, kind::ssh::Remote, proc, time};
use anyhow::{Context, Result, ensure};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

pub(crate) use service::{forward, serve};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Endpoint {
    xtd: String,
    socket: String,
}

fn seconds(value: Option<&str>, default: u64) -> Result<u64> {
    Ok(value.map(duration::parse).transpose()?.unwrap_or(default))
}

pub(super) fn validate(t: &Target, spec: &Spec) -> Result<()> {
    let Some(endpoint) = &spec.watchdog else {
        ensure!(t.uptime_max.is_none() && t.lease_ttl.is_none(), "external lease limits require a watchdog");
        return Ok(());
    };
    for path in [&endpoint.xtd, &endpoint.socket] {
        ensure!(Path::new(path).is_absolute() && !path.contains(['\0', '\n', '\r']), "invalid watchdog path");
    }
    let ttl = seconds(t.lease_ttl.as_deref(), 60)?;
    ensure!((6..=600).contains(&ttl), "watchdog lease_ttl must be 6s to 10m");
    let max = t.max_job_minutes.context("missing maximum job duration")? * 60;
    ensure!(seconds(t.uptime_max.as_deref(), max)? >= max, "watchdog uptime_max must cover max_job_minutes");
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    version: u8,
    socket: String,
    public_key: String,
    started: u64,
    expires_at: u64,
    uptime_until: u64,
    ttl: u64,
}

pub(super) fn provision(t: &Target, claim: &mut Claim) -> Result<Option<Ed25519KeyPair>> {
    let Some(endpoint) = t.machine.as_ref().and_then(|spec| spec.watchdog.as_ref()) else {
        return Ok(None);
    };
    let key = identity::ephemeral()?;
    let uptime = seconds(t.uptime_max.as_deref(), claim.bound()?)?;
    claim.watchdog = Some(Policy {
        version: 1,
        socket: endpoint.socket.clone(),
        public_key: identity::hex(key.public_key().as_ref()),
        started: claim.started,
        expires_at: claim.expires_at,
        uptime_until: claim.started.checked_add(uptime).context("uptime overflow")?,
        ttl: seconds(t.lease_ttl.as_deref(), 60)?,
    });
    Ok(Some(key))
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    account: String,
    name: String,
    lease: String,
    id: String,
    watchdog: Policy,
}

impl Binding {
    fn payload(&self, issued: u64) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&("crosstown/heartbeat/v1", self, issued))?)
    }
}

const FRAME: usize = 8 + 64;

struct Sender {
    key: Ed25519KeyPair,
    binding: Binding,
    program: String,
    remote: Remote,
    deadline: Option<Instant>,
}

impl Sender {
    fn pulse(&self, interruptible: bool) -> Result<()> {
        let p = &self.binding.watchdog;
        let issued = time::now_s();
        ensure!(issued < p.expires_at, "watchdog lease expired");
        let mut bytes = issued.to_be_bytes().to_vec();
        bytes.extend_from_slice(self.key.sign(&self.binding.payload(issued)?).as_ref());
        let limit = Instant::now() + Duration::from_secs((p.ttl / 3).min(8));
        let end = self.deadline.map_or(limit, |d| d.min(limit));
        let out = proc::output_limited(
            &mut self.remote.command(&[&self.program, "1", "heartbeat", &p.socket])?,
            Some(&bytes),
            Some(end),
            interruptible,
            256,
        )?;
        ensure!(out.status.success() && out.stdout == issued.to_be_bytes(), "watchdog did not acknowledge heartbeat");
        Ok(())
    }
}

pub(super) struct Heartbeat {
    stop: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Heartbeat {
    pub(super) fn start(
        t: &Target,
        remote: &Remote,
        claim: &Claim,
        key: Ed25519KeyPair,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let spec = t.machine.as_ref().context("no provider")?;
        let policy = claim.watchdog.clone().context("no watchdog policy")?;
        let every = Duration::from_secs(policy.ttl / 3);
        let sender = Sender {
            key,
            binding: Binding {
                account: spec.account.clone(),
                name: claim.name.clone(),
                lease: claim.lease.clone(),
                id: claim.id.clone().context("missing machine identity")?,
                watchdog: policy,
            },
            program: spec.watchdog.as_ref().context("missing boot watchdog")?.xtd.clone(),
            remote: remote.clone(),
            deadline,
        };
        // No snapshot is sent unless the image proves a live watchdog
        // accepted a renewal for this exact machine and lease.
        sender.pulse(true)?;
        let (stop, rx) = mpsc::channel();
        let thread = thread::Builder::new().name("rental-heartbeat".into()).spawn(move || {
            while rx.recv_timeout(every) == Err(mpsc::RecvTimeoutError::Timeout) {
                // Dropping the lease stops renewals. A signal can instead
                // mean drain an occupied rental, so keep renewing until
                // the borrower finishes or the lease reaches its deadline.
                if proc::check_wait(sender.deadline, false).is_err()
                    || time::now_s() >= sender.binding.watchdog.expires_at
                {
                    break;
                }
                if sender.pulse(false).is_err() {
                    eprintln!("xt: missed watchdog renewal, the machine may expire");
                }
            }
        })?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
