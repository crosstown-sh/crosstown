//! Signed, tenancy-wide OCI usage. Never do I/O with Oracle under queue.lock.
use super::{Hours, Plan};
use crate::{
    config::{Config, Target},
    http::Api,
    state::{State, write_atomic},
    time,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    time::{Duration, Instant},
};

fn hash(s: &[u8]) -> String {
    crate::identity::hex(ring::digest::digest(&ring::digest::SHA256, s).as_ref())
}

pub(super) fn resource(id: &str) -> String {
    hash(id.as_bytes())
}
pub(super) fn key(t: &Target, month: &str) -> Result<String> {
    let plan = t.oracle_allowance.as_ref().context("missing Oracle SKU policy")?;
    let bytes = serde_json::to_vec(&(&t.tenancy, &t.api_url, month, &plan.ocpu_sku, &plan.memory_sku))?;
    Ok(format!("machines/usage-{}", hash(&bytes)))
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Snapshot {
    attempted: u64,
    pub observed: Option<u64>,
    pub failed: bool,
    pub high: BTreeMap<String, Hours>,
    #[serde(default)]
    pub extra: BTreeMap<String, Hours>,
}

impl Snapshot {
    pub fn load(state: &State, t: &Target, month: &str) -> Result<Self> {
        let path = state.root.join(format!("{}.json", key(t, month)?));
        match fs::read(path) {
            Ok(raw) => {
                let s: Self = serde_json::from_slice(&raw)?;
                ensure!(s.high.values().chain(s.extra.values()).all(|h| h.valid()), "invalid Oracle usage cache");
                Ok(s)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub fn fresh(&self, now: u64) -> bool {
        !self.failed
            && !self.high.is_empty()
            && self.observed.and_then(|when| now.checked_sub(when)).is_some_and(|age| age <= 300)
    }
    pub(super) fn update(&mut self, now: u64, report: Result<BTreeMap<String, Hours>>) {
        self.attempted = now;
        self.failed = report.is_err();
        if let Ok(rows) = report {
            self.observed = Some(now);
            for (resource, value) in rows {
                let prior = self.high.entry(resource).or_default();
                *prior = prior.max(value);
            }
        }
    }
}

fn midnight(now: u64) -> String {
    let (y, m, d, ..) = time::civil(now);
    format!("{y:04}-{m:02}-{d:02}T00:00:00Z")
}
fn read(t: &Target, state: &State, name: &str, now: u64) -> Result<BTreeMap<String, Hours>> {
    let plan = t.oracle_allowance.as_ref().context("missing allowance")?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let vm = super::super::Vm::before(name, t, state, Some(deadline))?;
    let base = t
        .api_url
        .clone()
        .unwrap_or_else(|| format!("https://usageapi.{}.oci.oraclecloud.com", t.region.as_deref().unwrap_or_default()));
    let api = Api::oracle(&base, vm.signer);
    api.set_deadline(Some(deadline));
    let body = json!({"tenantId":t.tenancy,"timeUsageStarted":format!("{}-01T00:00:00Z",time::month(now)),
        "timeUsageEnded":midnight(now+86400),"granularity":"DAILY","queryType":"USAGE",
        "groupBy":["skuPartNumber","resourceId","unit"]});
    let mut rows = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut covered = [false; 2];
    let mut path = "/20200107/usage".to_owned();
    loop {
        let (page, next) = api.usage_page(&path, &body)?;
        add(&page, plan, &mut rows, &mut covered)?;
        let Some(token) = next else { break };
        ensure!(
            !token.is_empty() && token.len() <= 4096 && seen.len() < 100 && seen.insert(token.clone()),
            "invalid usage pagination"
        );
        let page = url::form_urlencoded::byte_serialize(token.as_bytes()).collect::<String>();
        path = format!("/20200107/usage?page={page}");
    }
    ensure!(covered == [true, true], "incomplete compute usage");
    Ok(rows)
}
fn add(page: &Value, plan: &Plan, rows: &mut BTreeMap<String, Hours>, covered: &mut [bool; 2]) -> Result<()> {
    for item in page["items"].as_array().context("missing usage items")? {
        let sku = item["skuPartNumber"].as_str().context("missing usage SKU")?;
        let idx = if sku == plan.ocpu_sku {
            0
        } else if sku == plan.memory_sku {
            1
        } else {
            continue;
        };
        ensure!(item["isForecast"].is_null() || item["isForecast"] == false, "forecast usage");
        let unit = item["unit"].as_str().context("missing unit")?.to_ascii_lowercase();
        ensure!(unit == ["ocpu per hour", "gigabyte per hour"][idx], "unexpected usage unit");
        let id = item["resourceId"].as_str().filter(|s| !s.is_empty()).context("unattributed usage")?;
        let qty =
            item["computedQuantity"].as_f64().filter(|q| q.is_finite() && *q >= 0.0).context("invalid quantity")?;
        let value = rows.entry(resource(id)).or_default();
        if idx == 0 {
            value.ocpu_hours += qty
        } else {
            value.gb_hours += qty
        }
        ensure!(value.valid(), "usage overflow");
        covered[idx] = true;
    }
    Ok(())
}

pub(crate) fn refresh(cfg: &Config, state: &State, name: &str, force: bool) -> Result<()> {
    let t = cfg.target(name)?;
    let now = time::now_s();
    let month = time::month(now);
    let key = key(t, &month)?;
    let _lock = state.lock(&format!("{key}.lock"))?;
    let mut cached = Snapshot::load(state, t, &month)?;
    if !force && now.checked_sub(cached.attempted).is_some_and(|age| age < if cached.failed { 15 } else { 120 }) {
        return Ok(());
    }
    cached.update(now, read(t, state, name, now));
    if !cached.failed {
        // Once outside use has been seen on a managed instance, later
        // local work cannot absorb it while the API is catching up.
        let _compute = state.lock("machines/compute.lock")?;
        let entries = state.ledger(&month)?;
        for (target, instance) in cfg.targets.iter().filter(|(_, v)| v.oracle_pool == t.oracle_pool) {
            let id = resource(instance.instance.as_deref().context("missing instance")?);
            let Some(reported) = cached.high.get(&id) else { continue };
            let mut local = Hours::default();
            for e in entries.iter().filter(|e| &e.target == target) {
                if let (Some(cpu), Some(mem)) = (e.core_seconds, e.gb_seconds) {
                    local = local + Hours { ocpu_hours: cpu / 3600., gb_hours: mem / 3600. };
                }
            }
            if let Some(s) = super::session(state, target)?.filter(|s| s.may_have_run) {
                local = local
                    + Hours::at(s.shape(), s.bound.min(now).saturating_sub(s.started.max(super::month_start(now))));
            }
            let extra = cached.extra.entry(id).or_default();
            *extra = extra.max(reported.minus(local));
        }
    }
    write_atomic(&state.root.join(format!("{key}.json")), &serde_json::to_vec(&cached)?)?;
    Ok(())
}

#[test]
fn parser_trial_compute_usage() {
    let plan: Plan = serde_json::from_value(json!({"ocpu_sku":"cpu","memory_sku":"mem"})).unwrap();
    let seed = br#"{"items":[{"skuPartNumber":"cpu","unit":"OCPU per hour","resourceId":"box","computedQuantity":4},{"skuPartNumber":"mem","unit":"Gigabyte per hour","resourceId":"box","computedQuantity":8}]}"#;
    crate::parser_trials::exercise(seed, |bytes| {
        let Ok(v) = serde_json::from_slice::<Value>(bytes) else { return false };
        let mut rows = BTreeMap::new();
        let mut covered = [false; 2];
        if add(&v, &plan, &mut rows, &mut covered).is_err() {
            return false;
        }
        assert!(rows.values().all(|h| h.valid()));
        for (i, sku) in ["cpu", "mem"].iter().enumerate() {
            assert_eq!(covered[i], v["items"].as_array().unwrap().iter().any(|row| row["skuPartNumber"] == *sku));
        }
        true
    });
}
