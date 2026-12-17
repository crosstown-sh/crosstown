//! Local measurements of encrypted worker connections. These are
//! diagnostics and never participate in admission or spending decisions.
#[cfg(test)]
mod tests;

use super::{State, budget, write_atomic};
use crate::{config, identity, time};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Counts {
    pub connections: u64,
    pub launch_channels: u64,
    pub sent_bytes: u64,
    pub received_bytes: u64,
}

impl Counts {
    fn add(&mut self, other: Self) {
        self.connections = self.connections.saturating_add(other.connections);
        self.launch_channels = self.launch_channels.saturating_add(other.launch_channels);
        self.sent_bytes = self.sent_bytes.saturating_add(other.sent_bytes);
        self.received_bytes = self.received_bytes.saturating_add(other.received_bytes);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Traffic {
    pub direct: Counts,
    pub relay: Counts,
}

impl Traffic {
    pub fn print(&self, name: &str, month: &str) {
        for (route, row) in [("direct", self.direct), ("relay", self.relay)] {
            if row != Counts::default() {
                println!(
                    "  {name} {month} {route}  {} connections, {} launch channels, {} bytes sent, {} bytes received",
                    row.connections, row.launch_channels, row.sent_bytes, row.received_bytes
                );
            }
        }
    }
}

// Names group historical usage. The live card must not inherit another
// machine's readings if its owner later reuses the same target name.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Month(BTreeMap<String, BTreeMap<String, Traffic>>);

fn pin(device: &str) -> String {
    identity::hex(ring::digest::digest(&ring::digest::SHA256, device.as_bytes()).as_ref())
}

const MAX_FILE: u64 = 4 << 20;

fn read(path: &Path) -> Result<Month> {
    let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Month::default()),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.len() <= MAX_FILE, "invalid traffic counters");
    Ok(serde_json::from_reader(file.take(MAX_FILE))?)
}

impl Month {
    pub fn load(state: &State, month: &str) -> Self {
        if !budget::valid_month(month) {
            return Self::default();
        }
        read(&state.root.join(format!("ssh/traffic-{month}.json"))).unwrap_or_default()
    }

    pub fn target(&self, name: &str, t: &config::Target) -> Option<&Traffic> {
        if t.kind != config::Kind::Xtd {
            return None;
        }
        self.0.get(name)?.get(&pin(t.worker_device.as_deref()?))
    }

    pub fn totals(self) -> BTreeMap<String, Traffic> {
        self.0
            .into_iter()
            .map(|(name, devices)| {
                let mut total = Traffic::default();
                for t in devices.values() {
                    total.direct.add(t.direct);
                    total.relay.add(t.relay);
                }
                (name, total)
            })
            .collect()
    }
}

// A transport helper owns one meter per authenticated worker socket.
// Flush deltas during long terminals and on close, including failed streams.
// A busy or unwritable diagnostics file must never fail or replay a job.
pub(crate) struct Meter {
    state: State,
    name: String,
    device: String,
    relay: bool,
    month: String,
    day: u64,
    last: Instant,
    pending: Counts,
}

impl Meter {
    pub fn new(state: &State, name: &str, device: &str, relay: bool, sent_bytes: u64, received_bytes: u64) -> Self {
        let now = time::now_s();
        Self {
            state: State { root: state.root.clone() },
            name: name.into(),
            device: pin(device),
            relay,
            month: time::month(now),
            day: now / 86400,
            last: Instant::now(),
            pending: Counts { connections: 1, sent_bytes, received_bytes, ..Default::default() },
        }
    }

    pub fn launch(&mut self) {
        self.observe(time::now_s(), Counts { launch_channels: 1, ..Default::default() });
    }

    pub fn bytes(&mut self, sent: usize, received: usize) {
        self.observe(
            time::now_s(),
            Counts { sent_bytes: sent as u64, received_bytes: received as u64, ..Default::default() },
        );
    }

    fn observe(&mut self, now: u64, delta: Counts) {
        if now / 86400 != self.day {
            let month = time::month(now);
            if month != self.month {
                let _ = self.flush(true);
                self.pending = Counts::default();
                self.month = month;
            }
            self.day = now / 86400;
        }
        self.pending.add(delta);
        if self.last.elapsed() >= Duration::from_secs(5) {
            let _ = self.flush(false);
            self.last = Instant::now();
        }
    }

    fn flush(&mut self, final_write: bool) -> Result<()> {
        if self.pending == Counts::default() {
            return Ok(());
        }
        let until = Instant::now() + Duration::from_millis(100);
        let _guard = loop {
            if let Some(lock) = self.state.try_lock("ssh/traffic.lock")? {
                break lock;
            }
            if !final_write || Instant::now() >= until {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let path = self.state.root.join(format!("ssh/traffic-{}.json", self.month));
        let mut month = read(&path)?;
        let total = month.0.entry(self.name.clone()).or_default().entry(self.device.clone()).or_default();
        if self.relay {
            total.relay.add(self.pending)
        } else {
            total.direct.add(self.pending)
        }
        let body = serde_json::to_vec(&month)?;
        ensure!(body.len() as u64 <= MAX_FILE, "too many traffic counters");
        write_atomic(&path, &body)?;
        self.pending = Counts::default();
        Ok(())
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        let _ = self.flush(true);
    }
}
