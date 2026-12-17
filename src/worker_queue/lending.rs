//! Lending belongs to the installed worker, never to the caller. Only
//! disposable, signed VM jobs may be interrupted when the owner returns.
use crate::{admission::Resources, availability::Console, time::Hours};
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{fs, io, path::Path, time::Duration};

pub(super) const PAUSED: &str = "lending-paused";
pub(super) const REASON: &str = "lending paused by owner";

pub(super) fn paused(run: &Path) -> Result<bool> {
    match fs::symlink_metadata(run.join(PAUSED)) {
        Ok(m) => {
            ensure!(m.is_dir(), "unexpected lending pause marker");
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lending {
    #[serde(deserialize_with = "seconds")]
    pub idle_for: u64,
    pub hours: Option<Hours>,
    #[serde(default)]
    pub on_battery: bool,
    pub cpu: u32,
    #[serde(deserialize_with = "crate::admission::size")]
    pub mem: u64,
    #[serde(deserialize_with = "crate::admission::size")]
    pub cache_disk: u64,
    pub runtime: super::Runtime,
    #[serde(deserialize_with = "seconds")]
    yield_after: u64,
}

fn seconds<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    crate::duration::parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}

impl Lending {
    pub fn validate(self) -> Result<()> {
        ensure!(self.runtime == super::Runtime::Vm, "lending requires runtime = \"vm\"");
        ensure!(!self.on_battery, "lending requires confirmed mains power");
        ensure!(self.idle_for > 0, "lending requires a positive idle_for");
        ensure!(self.yield_after > 0, "lending requires a positive yield_after");
        ensure!(self.cpu > 0 && self.mem > 0 && self.cache_disk > 0, "set positive lending limits");
        Ok(())
    }

    // Any slot can accept any approved image. Check the worst case without
    // multiplying untrusted sizes, or relying on a caller's resource estimate.
    pub fn fits(self, slots: u32, shape: Resources) -> Result<()> {
        ensure!(
            slots > 0
                && shape.cpu <= self.cpu / slots
                && shape.mem <= self.mem / u64::from(slots)
                && shape.disk <= self.cache_disk / u64::from(slots),
            "VM shape across all slots exceeds the lending limits"
        );
        Ok(())
    }

    pub fn grace(self) -> Duration {
        Duration::from_secs(self.yield_after)
    }

    pub fn owner_needs_machine(self, work: &Path) -> bool {
        // The full idle threshold applies to new work. A running VM can
        // finish if the owner goes idle again during the grace period.
        paused(&work.join("run")).unwrap_or(true)
            || Console::sample(true).waiting(self.hours, Some(1), Some(false)).is_some()
    }
}
