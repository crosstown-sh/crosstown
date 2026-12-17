//! Wake an owned worker only after placement has ruled out the alternatives.
//! The sender chooses the LAN endpoint. A relay never accepts packet bytes
//! or a network address from a caller.
use crate::{
    config::{Config, Target},
    duration,
    identity::agent,
    kind::ssh::Remote,
    placement,
    route::{self, Decision, TargetView, Waiter},
    state::{self, State, Ticket},
    time,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs, io,
    net::{Ipv4Addr, UdpSocket},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Deserialize)]
pub struct Wake {
    wait: Option<String>,
    #[serde(flatten)]
    route: Route,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Route {
    Relay { via: String },
    Local(Device),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Device {
    mac: String,
    broadcast: Ipv4Addr,
    port: Option<u16>,
}

impl Device {
    fn address(&self) -> Result<[u8; 6]> {
        let mut parts = self.mac.split(':');
        let mut address = [0; 6];
        for byte in &mut address {
            let part = parts.next().context("expected six MAC bytes")?;
            ensure!(part.len() == 2 && part.bytes().all(|c| c.is_ascii_hexdigit()), "invalid MAC address");
            *byte = u8::from_str_radix(part, 16)?;
        }
        ensure!(parts.next().is_none() && address[0] & 1 == 0 && address != [0; 6], "expected a unicast MAC address");
        Ok(address)
    }

    pub(crate) fn key(&self) -> String {
        crate::identity::hex(
            ring::digest::digest(&ring::digest::SHA256, self.mac.to_ascii_lowercase().as_bytes()).as_ref(),
        )
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.address()?;
        ensure!(
            self.broadcast.is_private() || self.broadcast.is_broadcast() || self.broadcast.is_loopback(),
            "use a private LAN broadcast or loopback address"
        );
        ensure!(self.port != Some(0), "invalid wake port");
        Ok(())
    }

    pub(crate) fn send(&self) -> Result<()> {
        self.validate()?;
        let address = self.address()?;
        let mut packet = [0xff; 102];
        for dest in packet[6..].as_chunks_mut::<6>().0 {
            dest.copy_from_slice(&address);
        }
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_broadcast(true)?;
        ensure!(
            socket.send_to(&packet, (self.broadcast, self.port.unwrap_or(9)))? == packet.len(),
            "short wake packet"
        );
        Ok(())
    }
}

impl Wake {
    fn report(&self) -> Result<Report> {
        Ok(Report {
            via: match &self.route {
                Route::Local(_) => None,
                Route::Relay { via } => Some(via.clone()),
            },
            wait_seconds: self.seconds()?,
            requested_at: time::now_s(),
            sent: None,
            ready_ms: None,
            error: None,
        })
    }
    pub fn relay(&self) -> bool {
        matches!(self.route, Route::Relay { .. })
    }

    pub fn seconds(&self) -> Result<u64> {
        let seconds = duration::parse(self.wait.as_deref().unwrap_or("1m"))?;
        ensure!((1..=600).contains(&seconds), "wake wait must be between 1s and 10m");
        Ok(seconds)
    }

    pub fn validate(&self, cfg: &Config, name: &str, target: &Target) -> Result<()> {
        ensure!(target.owned_worker() && target.is_own(), "wake requires an owned worker");
        self.seconds()?;
        match &self.route {
            Route::Local(device) => device.validate(),
            Route::Relay { via } => {
                let relay = cfg.target(via)?;
                ensure!(
                    via != name && relay.owned_worker() && relay.is_own() && relay.worker_queue,
                    "wake relay must be another owned worker with worker_queue enabled"
                );
                ensure!(
                    target.worker_device.is_none() || relay.worker_device.is_some(),
                    "use a signed wake relay for a signed worker"
                );
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct Report {
    via: Option<String>,
    requested_at: u64,
    wait_seconds: u64,
    sent: Option<bool>,
    pub ready_ms: Option<u64>,
    error: Option<String>,
}

struct Attempt {
    start: Instant,
    deadline: Instant,
    report: Report,
}

#[derive(Default)]
pub(crate) struct Attempts(BTreeMap<String, Attempt>);

impl Attempts {
    pub fn deadline(&self, name: &str) -> Option<Instant> {
        let attempt = self.0.get(name)?;
        (attempt.report.ready_ms.is_none() && attempt.report.error.is_none()).then_some(attempt.deadline)
    }

    // Runs under queue.lock. Never open a transport or a socket here.
    pub fn plan(
        &mut self,
        cfg: &Config,
        targets: &[TargetView],
        me: &Waiter,
        decision: &mut Decision,
    ) -> Result<Option<String>> {
        let mut waiting = false;
        for (name, Attempt { start, deadline, report }) in &mut self.0 {
            let Some(view) = targets.iter().find(|v| &v.name == name) else { continue };
            if report.ready_ms.is_none() && report.error.is_none() {
                if view.policy.machine.is_some() {
                    report.ready_ms = Some(start.elapsed().as_millis().try_into().unwrap_or(u64::MAX));
                } else if Instant::now() >= *deadline {
                    report.error =
                        Some(format!("worker did not answer within {}s of wake request", report.wait_seconds));
                } else if view.policy.unreachable && !view.policy.held {
                    waiting = true;
                    decision.reasons.insert(
                        name.clone(),
                        format!(
                            "waking, waiting for worker ({}s left)",
                            deadline.saturating_duration_since(Instant::now()).as_millis().div_ceil(1000)
                        ),
                    );
                }
            }
            if report.ready_ms.is_some() && view.policy.unreachable {
                report.error = Some("worker unreachable again after wake".into());
            }
            if let Some(error) = &report.error
                && view.policy.machine.is_none()
                && !view.policy.held
            {
                decision.impossible.insert(name.clone());
                decision.reasons.insert(name.clone(), error.clone());
            }
            decision.wakes.insert(name.clone(), report.clone());
        }
        if waiting || decision.target.is_some() {
            return Ok(None);
        }
        let viable = targets.iter().filter(|v| me.eligible.contains(&v.name) && !decision.impossible.contains(&v.name));
        // Do not wake a fleet on a speculative probe or because another
        // suitable machine is briefly busy. Try one offline choice at a time.
        if viable.clone().any(|v| !v.policy.unreachable || v.policy.held || v.room == 0) {
            return Ok(None);
        }
        let Some(view) = viable.filter(|v| !self.0.contains_key(&v.name)).min_by(|a, b| route::preference(a, b, me))
        else {
            return Ok(None);
        };
        let Some(config) = &cfg.target(&view.name)?.wake else { return Ok(None) };
        let wait = config.seconds()?;
        decision.wakes.insert(view.name.clone(), config.report()?);
        decision.reasons.insert(view.name.clone(), format!("unreachable, requesting wake (up to {wait}s)"));
        Ok(Some(view.name.clone()))
    }

    pub fn send(
        &mut self,
        cfg: &Config,
        state: &State,
        ticket: &Ticket,
        name: &str,
        quiet: bool,
    ) -> Result<Option<Report>> {
        let Some(config) = &cfg.target(name)?.wake else { return Ok(None) };
        let start = Instant::now();
        let mut report = config.report()?;
        match config.dispatch(cfg, state, ticket, name) {
            Ok(None) => return Ok(None),
            Ok(Some(sent)) => {
                report.sent = Some(sent);
                if !quiet {
                    let action = if sent { "wake packet sent" } else { "sharing recent wake request" };
                    eprintln!("xt: {name} {action}, waiting up to {}s for a fresh probe", report.wait_seconds);
                }
            }
            Err(e) => report.error = Some(format!("wake failed: {e}")),
        }
        let deadline = Instant::now() + Duration::from_secs(report.wait_seconds);
        self.0.insert(name.to_string(), Attempt { start, deadline, report: report.clone() });
        Ok(Some(report))
    }
}

impl Wake {
    fn dispatch(&self, cfg: &Config, state: &State, ticket: &Ticket, name: &str) -> Result<Option<bool>> {
        let target = cfg.target(name)?;
        let grant = agent::current(state)?;
        ensure!(grant.as_ref().map(agent::Grant::principal) == ticket.demand.principal, "wake grant changed");
        if let Some(g) = &grant {
            agent::verify_request(state, ticket, g)?;
            ensure!(g.allows(name), "worker outside agent grant");
        }
        let key = match &self.route {
            Route::Local(device) => device.key(),
            Route::Relay { via } => {
                ensure!(grant.as_ref().is_none_or(|g| g.allows(via)), "relay outside agent grant");
                ensure!(state.hold_reason(via).is_none(), "relay on hold");
                let dest = state::ssh::destination(cfg.target(via)?)?;
                crate::identity::hex(
                    ring::digest::digest(&ring::digest::SHA256, format!("{dest}/{name}").as_bytes()).as_ref(),
                )
            }
        };
        // Serialize only the device. A slow relay cannot hold up admissions
        // for other targets. A contender replans while this lock is held.
        let Some(_guard) = state.try_lock(&format!("capacity/wake-{key}.lock"))? else { return Ok(None) };
        if !state.has_ticket(ticket)
            || state.hold_reason(name).is_some()
            || crate::signals::stopping()
            || placement::latest(state, name, target).is_some()
        {
            return Ok(None);
        }
        let path = state.root.join("capacity").join(format!("wake-{key}"));
        let now = time::now_s();
        match fs::read_to_string(&path) {
            Ok(last) if now.saturating_sub(last.parse::<u64>()?) < 60 => return Ok(Some(false)),
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => (),
        }
        let sent = match &self.route {
            Route::Local(device) => {
                device.send().context("cannot send local wake packet")?;
                true
            }
            Route::Relay { via } => Remote::relay_wake(state, via, cfg.target(via)?, name)
                .with_context(|| format!("check relay {via} and its wake policy"))?,
        };
        state::write_atomic(&path, now.to_string().as_bytes())?;
        Ok(Some(sent))
    }
}
