//! Per-request demand and machine admission. Allocation holds the queue
//! lock while spending the same reading across all waiting requests.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::{
    capacity::Reading,
    classify::Class,
    config::Target,
    state::{RunMeta, RunState, State},
};

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Slots {
    Count(u32),
    Classes(BTreeMap<Class, u32>),
}

impl Slots {
    pub fn total(&self) -> u32 {
        match self {
            Self::Count(n) => *n,
            Self::Classes(by_class) => by_class.values().copied().fold(0, u32::saturating_add),
        }
    }
}

fn bytes(text: &str) -> Result<u64> {
    let split = text.bytes().take_while(u8::is_ascii_digit).count();
    let n = text[..split].parse::<u64>().context("expected an integer byte count")?;
    let power = match text[split..].to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 1,
        "m" | "mb" | "mib" => 2,
        "g" | "gb" | "gib" => 3,
        "t" | "tb" | "tib" => 4,
        _ => bail!("unknown size {text:?}, use 500M or 8G"),
    };
    n.checked_mul(1024_u64.pow(power)).context("size too large")
}

pub(crate) fn size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Size {
        Bytes(u64),
        Text(String),
    }
    match Size::deserialize(d)? {
        Size::Bytes(n) => Ok(n),
        Size::Text(v) => bytes(&v).map_err(serde::de::Error::custom),
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Resources {
    pub cpu: u32,
    #[serde(deserialize_with = "size")]
    pub mem: u64,
    #[serde(deserialize_with = "size")]
    pub disk: u64,
}

impl Resources {
    pub fn tag(tag: &str) -> bool {
        tag.starts_with("cpu:") || tag.starts_with("mem:") || tag.starts_with("disk:")
    }

    pub fn parse(needs: &[String]) -> Result<Self> {
        let mut r = Self::default();
        for need in needs {
            let Some((key, value)) = need.split_once(':') else { continue };
            let n = match key {
                "cpu" => {
                    let count = value.parse::<u32>().context("--need cpu expects a core count")?;
                    r.cpu = r.cpu.max(count);
                    u64::from(count)
                }
                "mem" => {
                    let n = bytes(value)?;
                    r.mem = r.mem.max(n);
                    n
                }
                "disk" => {
                    let n = bytes(value)?;
                    r.disk = r.disk.max(n);
                    n
                }
                _ => continue,
            };
            ensure!(n > 0, "--need {key} must be greater than zero");
        }
        Ok(r)
    }

    fn add(&mut self, other: Self) {
        self.cpu = self.cpu.saturating_add(other.cpu);
        self.mem = self.mem.saturating_add(other.mem);
        self.disk = self.disk.saturating_add(other.disk);
    }
}

fn digest(value: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, value).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Demand {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selectors: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) software: BTreeMap<String, crate::software::Requirements>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_software: Option<crate::software::Inventory>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cache_keys: BTreeMap<String, String>,
    pub class: Class,
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<crate::identity::agent::Principal>,
    pub needs: Resources,
    pub key: String,
}

impl Demand {
    pub fn new(class: Class, needs: Resources, workspace: &str, line: &str, dir: &str) -> Self {
        // These markers determine queue priority only. They do not grant authority.
        // Amp sets the last two. Its AMP_THREAD_ID is left out because a person's web terminal has it too.
        let agent = [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CODEX_THREAD_ID",
            "CURSOR_AGENT",
            "GEMINI_CLI",
            "AMP_CURRENT_THREAD_ID",
            "AGENT_THREAD_ID",
        ]
        .into_iter()
        .find_map(|name| {
            let value = std::env::var_os(name)?;
            if value.is_empty() || value == "0" {
                return None;
            }
            Some(name.into())
        });
        Self {
            selectors: Vec::new(),
            software: Default::default(),
            local_software: None,
            cache_keys: Default::default(),
            class,
            needs,
            agent,
            principal: None,
            key: digest(format!("{workspace}\0{dir}\0{line}").as_bytes()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    #[serde(default)]
    pub pressure_warning: bool,
    pub resources: Resources,
    pub learned_peak: Option<u64>,
    pub cold: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Used {
    reservations: Resources,
    classes: BTreeMap<Class, u32>,
    cold: BTreeMap<Class, bool>,
}

impl Used {
    pub fn consume(&mut self, class: Class, claim: &Claim) {
        self.reservations.add(claim.resources);
        *self.classes.entry(class).or_default() += 1;
        if claim.cold {
            self.cold.insert(class, true);
        }
    }
}

/// At most five completed, measured commands in this workspace. Only
/// measurements with a matching run ID and workspace are usable.
pub fn peaks(
    state: &State,
    runs: &[RunMeta],
    target: &str,
    image: Option<&str>,
    keys: &[&str],
) -> BTreeMap<String, u64> {
    let mut recent: Vec<_> = runs
        .iter()
        .filter(|m| {
            m.target.as_deref() == Some(target)
                && m.state == RunState::Done
                && !m.demand.key.is_empty()
                && keys.contains(&m.demand.key.as_str())
        })
        .collect();
    recent.sort_by_key(|m| std::cmp::Reverse((m.ended, m.id.as_str())));
    let mut peaks = BTreeMap::<String, u64>::new();
    let mut counts = BTreeMap::<&str, u8>::new();
    for m in recent {
        let count = counts.entry(&m.demand.key).or_default();
        if *count >= 5 {
            continue;
        }
        let Ok(data) = std::fs::read(state.run_dir(&m.id).join("usage.json")) else { continue };
        let Ok(usage) = serde_json::from_slice::<serde_json::Value>(&data) else { continue };
        if usage["run"] != m.id || usage["workspace"] != m.workspace || usage["image"].as_str() != image {
            continue;
        }
        let Some(peak) = usage["peak_bytes"].as_u64().filter(|n| *n > 0) else { continue };
        *count += 1;
        let high = peaks.entry(m.demand.key.clone()).or_default();
        *high = (*high).max(peak);
    }
    peaks
}

#[derive(Clone, Debug)]
pub struct Machine {
    pub(crate) guest: Option<Resources>,
    pub owner_wait: Option<&'static str>,
    pub reading: Reading,
    pub reserve: Resources,
    pub limits: BTreeMap<Class, u32>,
    pub slots: u32,
    pub peaks: BTreeMap<String, u64>,
    pub used: Used,
}

pub enum Fit {
    Ready(Claim),
    Busy(String),
    Impossible(String),
}

impl Machine {
    pub(crate) fn new(
        t: &Target,
        reading: Reading,
        peaks: BTreeMap<String, u64>,
        used: Used,
        console: crate::availability::Console,
    ) -> Self {
        let limits = match &t.slots {
            Some(Slots::Classes(limits)) => limits.clone(),
            _ => BTreeMap::new(),
        };
        Self {
            guest: if t.worker_vm() {
                reading.vm_image.as_ref().map(crate::worker_vm::Offer::resources)
            } else {
                crate::kind::vm::resources(t)
            },
            owner_wait: console.waiting(t.hours, t.idle_for, t.on_battery),
            reading,
            limits,
            slots: t.capacity(),
            reserve: t.reserve,
            peaks,
            used,
        }
    }

    pub fn fit(&self, d: &Demand) -> Fit {
        self.check(d, &self.used)
    }

    // Only a physical resource shortage needs two quiet samples. A slot or
    // another command's reservation can be reused immediately on release.
    pub fn overloaded(&self, d: &Demand) -> bool {
        matches!(self.check(d, &Used::default()), Fit::Busy(_))
    }

    fn check(&self, d: &Demand, usage: &Used) -> Fit {
        // A VM claim includes the full boot disk and assigned memory, even
        // for a tiny command. A request cannot resize an approved image.
        let mut needs = d.needs;
        if let Some(shape) = self.guest {
            if needs.cpu > shape.cpu || needs.mem > shape.mem || needs.disk > 0 {
                return Fit::Impossible(format!(
                    "VM has {} vCPUs and {} bytes of memory, no guaranteed guest disk space",
                    shape.cpu, shape.mem
                ));
            }
            needs = shape;
        }
        let peak = self.peaks.get(&d.key).copied();
        let mem = if needs.mem > 0 { needs.mem } else { peak.unwrap_or(0) };
        let r = &self.reading;
        let used = &usage.reservations;
        let cpu = needs.cpu.max(u32::from(self.reserve.cpu > 0));
        if u64::from(self.reserve.cpu) + u64::from(cpu) > r.cpus as u64 {
            return Fit::Impossible(format!("needs {cpu} CPU cores beyond the reserve on a {}-core machine", r.cpus));
        }
        if let Some(total) = r.total_memory_bytes
            && (self.reserve.mem >= total || mem > total - self.reserve.mem)
        {
            return Fit::Impossible(format!(
                "needs {mem} bytes of memory plus {} reserved, machine has {total}",
                self.reserve.mem
            ));
        }
        if self.reserve.disk >= r.total_disk_bytes || needs.disk > r.total_disk_bytes - self.reserve.disk {
            return Fit::Impossible(format!(
                "needs {} bytes of disk plus {} reserved, machine has {}",
                needs.disk, self.reserve.disk, r.total_disk_bytes
            ));
        }
        if let Some(reason) = self.owner_wait {
            return Fit::Busy(reason.into());
        }
        let classified = d.class != Class::Pass;
        // A fixed guest already claims its entire memory allocation. Its
        // first command need not exclude another fully reserved guest.
        let cold = self.guest.is_none() && classified && peak.is_none();
        let current = usage.classes.get(&d.class).copied().unwrap_or(0);
        if classified && ((cold && current > 0) || usage.cold.contains_key(&d.class)) {
            return Fit::Busy(format!("unmeasured {} must run alone in its class", d.class.name()));
        }
        if let Some(limit) = self.limits.get(&d.class)
            && current >= *limit
        {
            return Fit::Busy(format!("{} slots {current} of {limit}", d.class.name()));
        }
        if cpu > 0 {
            let Some(load) = r.load_one else { return Fit::Busy("CPU load unavailable".into()) };
            if load + f64::from(cpu) + f64::from(self.reserve.cpu) + f64::from(used.cpu) > r.cpus as f64 {
                return Fit::Busy(format!("load {load:.1} on {} cores, needs {cpu} cores", r.cpus));
            }
        }
        if r.free_disk_bytes.saturating_sub(used.disk) < self.reserve.disk + needs.disk {
            return Fit::Busy(format!(
                "{} bytes of disk free, needs {} plus {} reserved",
                r.free_disk_bytes, needs.disk, self.reserve.disk
            ));
        }
        let pressure = crate::relief::level(r);
        let mut claim = Claim {
            pressure_warning: pressure == crate::relief::Level::Warning,
            resources: Resources { cpu, mem, disk: needs.disk },
            learned_peak: peak,
            cold,
        };
        if classified || mem > 0 || self.reserve.mem > 0 {
            let Some(free) = r.free_memory_bytes else { return Fit::Busy("free memory unavailable".into()) };
            let available = free.saturating_sub(self.reserve.mem).saturating_sub(used.mem);
            if pressure == crate::relief::Level::Critical {
                return Fit::Busy("critical memory pressure".into());
            }
            if available == 0 || mem > available {
                return Fit::Busy(format!(
                    "{free} bytes free, {} reserved, {} claimed, needs {mem}",
                    self.reserve.mem, used.mem
                ));
            }
            if mem == 0 {
                claim.resources.mem = available.div_ceil(u64::from(self.slots));
            }
        }
        Fit::Ready(claim)
    }
}

pub fn requires_probe(t: &Target) -> bool {
    t.image_manifest.is_some()
        || t.vm.is_some()
        || t.worker_queue
        || t.wake.is_some()
        || t.reserve != Resources::default()
        || matches!(t.slots, Some(Slots::Classes(_)))
        || t.xtd_path.is_some()
}

pub fn uses_probe(t: &Target, d: &Demand) -> bool {
    t.shares_host_resources()
        || (t.probes_worker()
            && (requires_probe(t)
                || !t.cache_key_files.is_empty()
                || d.needs != Resources::default()
                || d.class != Class::Pass))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{capacity::Pressure, config::Config};

    fn machine() -> Machine {
        let cfg = Config::parse(
            r#"
            [targets.here]
            kind = "local"
            slots = { test = 2, build = 1 }
            reserve = { mem = "2G", cpu = 1, disk = "1G" }
        "#,
        )
        .unwrap();
        let reading = Reading {
            vm_image: None,
            image_cached: None,
            worker_queue: None,
            software: None,
            sampled_at: 1,
            os: "example".into(),
            arch: "example".into(),
            slots: vec![],
            cpus: 8,
            load_one: Some(2.),
            memory_pressure: None,
            swap_used_bytes: None,
            total_memory_bytes: Some(16 << 30),
            free_memory_bytes: Some(8 << 30),
            total_disk_bytes: 64 << 30,
            free_disk_bytes: 8 << 30,
        };
        Machine::new(cfg.target("here").unwrap(), reading, BTreeMap::new(), Used::default(), Default::default())
    }

    fn test_run(needs: &[&str]) -> Demand {
        Demand {
            class: Class::Test,
            needs: Resources::parse(&needs.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap(),
            key: "suite".into(),
            ..Default::default()
        }
    }

    #[test]
    fn vm_reserves_the_full_shape_and_rejects_an_oversized_request() {
        let mut m = machine();
        let shape = Resources { cpu: 2, mem: 4 << 30, disk: 5 << 30 };
        m.guest = Some(shape);
        let d = test_run(&["mem:1G", "cpu:1"]);
        let Fit::Ready(claim) = m.fit(&d) else { panic!() };
        assert!(!claim.cold);
        assert_eq!(claim.resources, shape);
        for need in ["cpu:3", "mem:5G", "disk:1M"] {
            assert!(matches!(m.fit(&test_run(&[need])), Fit::Impossible(_)));
        }
        m.used.consume(d.class, &claim);
        assert!(matches!(m.fit(&d), Fit::Busy(_)));
        m.reading.free_disk_bytes = 12 << 30;
        m.reading.free_memory_bytes = Some(11 << 30);
        let Fit::Ready(second) = m.fit(&d) else { panic!() };
        assert_eq!(second.resources, shape);
    }

    #[test]
    fn a_cold_run_takes_a_share_and_excludes_only_its_class() {
        let mut m = machine();
        let mut d = test_run(&[]);
        let Fit::Ready(claim) = m.fit(&d) else { panic!() };
        assert!(claim.cold);
        assert_eq!(claim.resources.mem, 2 << 30);
        m.used.consume(d.class, &claim);
        m.peaks.insert(d.key.clone(), 1024);
        assert!(matches!(m.fit(&d), Fit::Busy(_)));
        assert!(!m.overloaded(&d));
        d.class = Class::Build;
        assert!(matches!(m.fit(&d), Fit::Ready(_)));
    }

    #[test]
    fn requests_spend_the_reading_once_and_explicit_sizes_override_history() {
        let mut m = machine();
        let d = test_run(&[]);
        m.peaks.insert(d.key.clone(), 4 << 30);
        let Fit::Ready(c) = m.fit(&d) else { panic!() };
        assert_eq!(c.resources.mem, 4 << 30);
        assert!(!c.cold);
        m.used.consume(d.class, &c);
        assert!(matches!(m.fit(&d), Fit::Busy(_)));
        assert!(!m.overloaded(&d));
        let Fit::Ready(smaller) = m.fit(&test_run(&["mem:2GiB"])) else { panic!() };
        m.used.consume(d.class, &smaller);
        assert!(matches!(m.fit(&d), Fit::Busy(reason) if reason.contains("slots 2 of 2")));
    }

    #[test]
    fn temporary_pressure_and_impossible_requests_are_distinct() {
        let mut m = machine();
        for need in ["mem:7G", "disk:8G", "cpu:6"] {
            assert!(m.overloaded(&test_run(&[need])), "{need}");
        }
        for need in ["mem:15G", "disk:64G", "cpu:8"] {
            assert!(matches!(m.fit(&test_run(&[need])), Fit::Impossible(_)), "{need}");
        }
        m.reading.memory_pressure = Some(Pressure::MacosLevel(4));
        assert!(m.overloaded(&test_run(&[])));
        for bad in ["cpu:0", "mem:", "disk:5%", "mem:18446744073709551615G"] {
            assert!(Resources::parse(&[bad.into()]).is_err());
        }
    }

    #[test]
    fn use_the_highest_of_five_recent_verified_measurements() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::at(dir.path().to_owned()).unwrap();
        let mut runs = Vec::new();
        for (i, peak) in [99, 1, 4, 3, 5, 2, 88, 77, 66].into_iter().enumerate() {
            let (id, _owner) = state.reserve_run().unwrap();
            let usage = serde_json::json!({
                "peak_bytes": peak, "workspace": if i == 6 { "other" } else { "app" },
                "run": if i == 7 { "wrong" } else { &id }
            });
            std::fs::write(state.run_dir(&id).join("usage.json"), usage.to_string()).unwrap();
            runs.push(RunMeta {
                id,
                workspace: "app".into(),
                demand: test_run(&[]),
                target: Some("here".into()),
                state: if i == 8 { RunState::Running } else { RunState::Done },
                ended: Some(i as u64),
                ..Default::default()
            });
        }
        assert_eq!(peaks(&state, &runs, "here", None, &["suite"])["suite"], 5);
        assert!(peaks(&state, &runs, "box", None, &["suite"]).is_empty());
        assert!(peaks(&state, &runs, "here", Some("different"), &["suite"]).is_empty());
        assert!(peaks(&state, &runs, "here", None, &["other"]).is_empty());
    }
}
