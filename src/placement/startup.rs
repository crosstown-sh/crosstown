//! Time from entering the connector until its worker is ready or an
//! executor reports a running job. Never infer startup from job duration.
use super::{RunMeta, RunState, Target, median};
use serde::{Deserialize, Serialize};
use std::{sync::OnceLock, time::Instant};

pub struct Clock {
    start: Instant,
    millis: OnceLock<u64>,
}

impl Clock {
    pub fn new() -> Self {
        Self { start: Instant::now(), millis: OnceLock::new() }
    }
    pub fn ready(&self) {
        self.millis.get_or_init(|| self.start.elapsed().as_millis().try_into().unwrap_or(u64::MAX));
    }
    pub(crate) fn record_millis(&self, millis: u64) {
        let _ = self.millis.set(millis);
    }
    pub fn observation(&self, name: &str, t: &Target) -> Option<Observation> {
        Some(Observation { millis: *self.millis.get()?, destination: destination(name, t)? })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    pub millis: u64,
    destination: String,
}

// A change of runner, offer, adapter or host invalidates the old sample.
// Keep credentials, URLs and private host identifiers out of the record.
fn destination(name: &str, t: &Target) -> Option<String> {
    let ci = crate::state::ci::Reservation::new(name, t);
    let bytes = serde_json::to_vec(&(
        ci.destination,
        ci.provider,
        crate::state::ssh::destination(t).ok()?,
        &t.runs_on,
        &t.resource_class,
        &t.executor,
        &t.image,
        &t.os,
        &t.arch,
        &t.user,
    ))
    .ok()?;
    let bytes =
        if let Some(engine) = &t.container { serde_json::to_vec(&(bytes, engine, &t.egress)).ok()? } else { bytes };
    let hash = ring::digest::digest(&ring::digest::SHA256, &bytes);
    Some(hash.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

#[derive(Clone, Debug, Serialize)]
pub struct Estimate {
    pub source: &'static str,
    pub seconds: u64,
    pub samples: usize,
    pub last_measured: Option<u64>,
}
impl Estimate {
    fn fixed(source: &'static str, seconds: u64) -> Self {
        Self { source, seconds, samples: 0, last_measured: None }
    }
}

pub fn estimate(name: &str, t: &Target, runs: &[RunMeta], now: u64) -> Option<Estimate> {
    if let Some(text) = &t.start_time {
        return Some(Estimate::fixed("configured", crate::duration::parse(text).ok()?));
    }
    if t.in_place() {
        return Some(Estimate::fixed("in place", 0));
    }
    let mut key = None;
    let mut recent = Vec::new();
    for m in runs {
        let (Some(sample), Some(end)) = (&m.startup, m.ended) else { continue };
        if m.target.as_deref() != Some(name)
            || m.state != RunState::Done
            || m.slot.is_none()
            || m.lease.is_some()
            || now.checked_sub(end).is_none_or(|age| age > 7 * 86400)
            || key.get_or_insert_with(|| destination(name, t)).as_ref() != Some(&sample.destination)
        {
            continue;
        }
        recent.push((end, m.ended_us, &m.id, sample.millis));
        recent.sort_unstable_by(|a, b| b.cmp(a));
        recent.truncate(5);
    }
    let last_measured = Some(recent.first()?.0);
    let seconds = median(recent.iter().map(|v| v.3).collect()).div_ceil(1000);
    Some(Estimate { source: "local run history", seconds, samples: recent.len(), last_measured })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn configured_estimates_are_inherited_and_overridable() {
        let raw = r#"[providers.squad]
start_time="1m2s"
[targets.here]
kind="local"
provider="squad"
[targets.second]
kind="local"
provider="squad"
start_time="3s""#;
        let cfg = Config::parse(raw).unwrap();
        for (name, n) in [("here", 62), ("second", 3)] {
            let e = estimate(name, cfg.target(name).unwrap(), &[], 0).unwrap();
            assert_eq!((e.seconds, e.samples, e.source), (n, 0, "configured"));
        }
        for bad in ["1m2s", "3s"] {
            assert!(Config::parse(&raw.replace(bad, "unknown")).is_err())
        }
    }

    #[test]
    fn recent_startup_excludes_failures_stale_samples_and_changed_runners() {
        let cfg = Config::parse("[targets.job]\nkind='github'\nrepo='o/r'\nruns_on='runner-one'").unwrap();
        let t = cfg.target("job").unwrap();
        let now = 900000;
        let m = |end, millis| RunMeta {
            state: RunState::Done,
            slot: Some(1),
            target: Some("job".to_owned()),
            ended: Some(end),
            startup: Some(Observation { destination: destination("job", t).unwrap(), millis }),
            ..Default::default()
        };
        let mut runs = vec![
            m(1, 30000),
            m(now + 1, 50000),
            RunMeta { state: RunState::Failed, ..m(now, 90000) },
            RunMeta { lease: Some("held".into()), ..m(now, 60000) },
            RunMeta { slot: None, ..m(now, 80000) },
        ];
        assert!(estimate("job", t, &runs, now).is_none());
        for (age, ms) in [(5, 100000), (3, 2001), (2, 1000), (4, 85000), (1, 1900), (6, 120000)] {
            runs.push(m(now - age, ms));
        }
        let e = estimate("job", t, &runs, now).unwrap();
        assert_eq!((e.samples, e.seconds, e.last_measured), (5, 3, Some(now - 1)));
        let mut changed = t.clone();
        changed.runs_on = Some(toml::Value::String("runner-two".into()));
        assert!(estimate("job", &changed, &runs, now).is_none());
        let clock = Clock::new();
        assert!(clock.observation("job", t).is_none());
        clock.ready();
        let first = clock.observation("job", t).unwrap();
        clock.ready();
        assert_eq!(clock.observation("job", t).unwrap(), first);
    }
}
