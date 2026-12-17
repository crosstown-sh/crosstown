//! Provider APIs built into xt, beside the protocol and CLI adapters. A
//! driver answers the same four operations (list, acquire, inspect, release)
//! with the same guarantees, so every machine shares one lifecycle: intent
//! before creation, pinned SSH, recovery, sweep, the ledger and offer order.
//!
//! A new provider adds a `Name`, a module that implements `Driver`, and its
//! rules in `validate`. Nothing else in the lifecycle changes.
mod aws;
mod boat;

use super::{Claim, Spec, endpoint::Fields, io::Status};
use crate::{
    config::Target,
    state::{State, write_atomic},
    time,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Name {
    Boat,
    Aws,
}

impl Name {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Boat => "boat",
            Self::Aws => "aws",
        }
    }
}

/// One machine as the provider lists it. Ownership is checked by the caller.
pub(super) struct Listed {
    pub name: String,
    pub id: String,
    pub lease: Option<String>,
    pub account: Option<String>,
}

/// The provider's answer to a create. A refusal is an answer, not a lost
/// reply: it is the provider's statement that it made nothing.
pub(super) enum Created {
    Id(String),
    Refused(Refusal),
}

pub(super) struct Refusal {
    /// Static text and a validated provider code, never a raw reply.
    pub reason: String,
    /// The provider is full: another offer or provider may be tried.
    pub capacity: bool,
    /// Applies to the whole account, not this offer alone.
    pub everywhere: bool,
    /// Seconds before this provider should be asked again.
    pub retry_after: u64,
}

pub(super) trait Driver {
    /// Every machine carrying this account's marker, in every state.
    fn list(&self) -> Result<Vec<Listed>>;
    /// Create at most one machine under the claim's name, with the claim's
    /// expiry enforced by the provider.
    fn create(&self, claim: &Claim) -> Result<Created>;
    /// The claim's machine. With `connect`, a ready machine also returns a
    /// pinned SSH endpoint for this lease's login key.
    fn inspect(&self, claim: &Claim, connect: bool) -> Result<Status>;
    /// Delete the claim's machine and prove it gone. Returns charged seconds.
    /// Safe to repeat, including after a lost reply.
    fn release(&self, state: &State, claim: &Claim) -> Result<u64>;
}

pub(super) struct Call<'a> {
    pub target: &'a Target,
    pub spec: &'a Spec,
    pub offer: &'a BTreeMap<String, String>,
    pub deadline: Option<Instant>,
    pub interruptible: bool,
}

impl Call<'_> {
    /// Each request gets the adapter's per-call limit within the job deadline.
    pub fn limit(&self) -> Instant {
        let end = Instant::now() + Duration::from_secs(if self.interruptible { 30 } else { 12 });
        self.deadline.map_or(end, |d| d.min(end))
    }
}

pub(super) fn open<'a>(name: Name, call: Call<'a>) -> Result<Box<dyn Driver + 'a>> {
    match name {
        Name::Boat => Ok(Box::new(boat::Boat::new(call)?)),
        Name::Aws => Ok(Box::new(aws::Aws::new(call)?)),
    }
}

pub(super) fn validate(name: Name, t: &Target, spec: &Spec) -> Result<()> {
    let title = name.title();
    ensure!(spec.pinned_ssh, "the {title} driver requires pinned_ssh = true: the provider supplies the host key");
    ensure!(spec.watchdog.is_none() && t.warm == 0, "the {title} driver has no image watchdog or warm pool");
    ensure!(
        t.identity.is_none() && t.port.is_none(),
        "the {title} driver makes a login key for each lease and takes the port from the provider"
    );
    match name {
        Name::Boat => {
            ensure!(spec.env.len() == 1, "the {title} driver needs exactly one env entry: its API key variable");
            boat::validate(t, spec)
        }
        Name::Aws => aws::validate(t, spec),
    }
}

/// A local fixture's address: plain HTTP to a loopback port, nothing else.
fn loopback(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "http"
            && matches!(u.host_str(), Some("127.0.0.1" | "[::1]"))
            && u.port().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none()
    })
}

/// Setup's check of what the aws driver will validate: its offers, the
/// Scheduler role and a profile name.
pub(crate) fn aws_setup(offers: &[&BTreeMap<String, String>], role: &str, profile: Option<&str>) -> bool {
    offers.iter().all(|o| aws::check_offer(o).is_ok()) && aws::role_arn(role) && profile.is_none_or(aws::profile_name)
}

/// The variables the aws driver reads, and the one a stored sign-in fills.
pub(crate) const AWS_ENV: [&str; 3] = aws::ENV;
pub(crate) const AWS_LOGIN_ENV: &str = aws::LOGIN_ENV;

/// A boat size's rate against its default size, for setup presets.
pub(crate) fn size_rate(size: &str) -> Option<f64> {
    boat::rate(size)
}

pub(super) fn listed_fields() -> Fields {
    Fields::none()
}

#[derive(Default, Serialize, Deserialize)]
struct Cooling {
    until: u64,
    reason: String,
}

fn cooling_path(state: &State, t: &Target) -> std::path::PathBuf {
    state.root.join(format!("refused-{}.json", t.provider_key()))
}

fn offer_key(t: &Target, index: usize) -> Result<String> {
    let offer = if index == 0 { &t.offer } else { t.fallback_offers.get(index - 1).context("unknown offer")? };
    Ok(serde_json::to_string(offer)?)
}

fn read_cooling(state: &State, t: &Target) -> BTreeMap<String, Cooling> {
    std::fs::read(cooling_path(state, t)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Why this offer shouldn't be asked yet: a provider refusal whose
/// retry-after hasn't passed. Placement treats it as an explicit refusal,
/// so a group tries its next provider instead of asking again at once.
pub(super) fn cooling(state: &State, t: &Target, index: usize) -> Result<Option<String>> {
    if t.machine.as_ref().is_none_or(|spec| spec.driver.is_none()) {
        return Ok(None);
    }
    let now = time::now_s();
    let all = read_cooling(state, t);
    let key = offer_key(t, index)?;
    Ok([key.as_str(), "*"].iter().filter_map(|k| all.get(*k)).find(|c| c.until > now).map(|c| {
        let (y, m, d, h, mi, s) = time::civil(c.until);
        format!("{}, retry after {y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z", c.reason)
    }))
}

pub(super) fn cool(state: &State, t: &Target, index: usize, refusal: &Refusal) -> Result<()> {
    let _lock = state.lock(&format!("refused-{}.lock", t.provider_key()))?;
    let now = time::now_s();
    let mut all = read_cooling(state, t);
    all.retain(|_, c| c.until > now);
    let key = if refusal.everywhere { "*".to_owned() } else { offer_key(t, index)? };
    let until = now.saturating_add(refusal.retry_after.clamp(1, 86_400));
    let entry = all.entry(key).or_default();
    if until > entry.until {
        *entry = Cooling { until, reason: refusal.reason.clone() };
    }
    write_atomic(&cooling_path(state, t), &serde_json::to_vec(&all)?)?;
    Ok(())
}
