//! Find the machines a member can already reach, on the tailnet or in
//! ~/.ssh/config, look at them in parallel with the member's own SSH and
//! suggest a target for each. Nothing is saved here: the chosen machines go
//! through the same preview and apply as every other connection.
use super::{Change, Hint, Table, Value, connections::Inventory, literal, tailnet};
use crate::kind::ssh::{Survey, WORKER_PLATFORMS};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value as Json, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// At most this many SSH checks run at once.
pub(crate) const AT_ONCE: usize = 8;
/// Each check gives up after this long.
pub(crate) const CHECK_LIMIT: Duration = Duration::from_secs(10);
/// A checkout directory under the remote login's home, when none is given.
pub(crate) const WORK_DIR: &str = ".local/share/crosstown/work";

/// One machine the member may add.
struct Found {
    device: String,
    host: String,
    hostname: String,
    os: Option<String>,
    online: Option<bool>,
    last_seen: Option<String>,
    tags: Vec<String>,
    tailscale_ssh: bool,
    shared: bool,
    skip: Option<&'static str>,
    host_keys: Vec<String>,
    addresses: Vec<String>,
}

impl From<tailnet::Device> for Found {
    fn from(d: tailnet::Device) -> Self {
        Found {
            device: d.device,
            host: d.host,
            hostname: d.hostname,
            os: Some(d.os),
            online: Some(d.online),
            last_seen: d.last_seen,
            tags: d.tags,
            tailscale_ssh: d.tailscale_ssh,
            shared: d.shared,
            skip: d.skip,
            host_keys: d.host_keys,
            addresses: d.addresses,
        }
    }
}

fn inventory(from: Inventory, include_shared: bool) -> Result<(Vec<Found>, Vec<u8>)> {
    match from {
        Inventory::Tailnet => {
            let devices = tailnet::read(include_shared).map_err(|p| Hint(p.message()))?;
            Ok((devices.into_iter().map(Found::from).collect(), Vec::new()))
        }
        Inventory::Aliases => {
            let found = super::discover(false, None).map_err(|_| Hint("Could not read the local SSH aliases."))?;
            let list = found
                .candidates
                .into_keys()
                .map(|alias| Found {
                    device: alias.clone(),
                    hostname: alias.clone(),
                    host: alias,
                    os: None,
                    online: None,
                    last_seen: None,
                    tags: vec![],
                    tailscale_ssh: false,
                    shared: false,
                    skip: None,
                    host_keys: vec![],
                    addresses: vec![],
                })
                .collect();
            // HostName, User and other directives can change without changing an alias.
            Ok((list, found.source))
        }
    }
}

/// Target and group names in use, and the destination each target reaches.
#[derive(Default)]
pub(crate) struct Existing {
    names: BTreeSet<String>,
    hosts: BTreeMap<String, String>,
}

fn destination(host: &str) -> String {
    let address = host.rsplit_once('@').map_or(host, |(_, h)| h);
    address.strip_suffix('.').unwrap_or(address).to_ascii_lowercase()
}

impl Existing {
    pub(crate) fn read(raw: &str) -> Self {
        let table = toml::from_str::<Table>(raw).unwrap_or_default();
        let mut existing = Self::default();
        for section in ["targets", "groups"] {
            let Some(entries) = table.get(section).and_then(Value::as_table) else { continue };
            for (name, body) in entries {
                existing.names.insert(name.clone());
                if section == "targets"
                    && let Some(host) = body.get("host").and_then(Value::as_str)
                {
                    existing.hosts.entry(destination(host)).or_insert_with(|| name.clone());
                }
            }
        }
        existing
    }

    fn target(&self, found: &Found) -> Option<&String> {
        std::iter::once(&found.host).chain(&found.addresses).find_map(|h| self.hosts.get(&destination(h)))
    }
}

/// One slot for every 4 cores and 8 GiB of memory, whichever allows fewer,
/// from 1 to 8. A machine that reports neither gets 1.
pub(crate) fn suggest_slots(cpus: Option<u32>, memory_bytes: Option<u64>) -> u32 {
    let by_cores = cpus.map_or(1, |n| n / 4);
    let by_memory = memory_bytes.map_or(1, |b| u32::try_from(b >> 33).unwrap_or(u32::MAX));
    by_cores.min(by_memory).clamp(1, 8)
}

/// A target name from the device's own hostname, unique among `taken`.
fn suggest_name(found: &Found, taken: &mut BTreeSet<String>) -> String {
    let mut base = String::new();
    for c in found.hostname.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() || c == '_' {
            base.push(c);
        } else if !base.is_empty() && !base.ends_with('-') {
            base.push('-');
        }
    }
    base.truncate(48);
    let base = base.trim_end_matches('-').to_owned();
    let base = if literal(&base) { base } else { found.device.chars().take(48).collect() };
    let mut name = base.clone();
    let mut n = 2;
    while taken.contains(&name) || name == "auto" {
        name = format!("{base}-{n}");
        n += 1;
    }
    taken.insert(name.clone());
    name
}

/// ACL tags carried over as target tags, without `tag:`. Tags that a target
/// cannot carry, such as `os`, are left out.
fn carried(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags.iter().filter_map(|t| t.strip_prefix("tag:")) {
        if super::connections::custom_tag(tag) && !out.iter().any(|t| t == tag) {
            out.push(tag.to_owned());
        }
    }
    out
}

pub(crate) fn valid_select_tag(tag: &str) -> bool {
    tag.len() <= 128 && tag.strip_prefix("tag:").is_some_and(super::connections::segment)
}

/// Run `look` for every job, at most `at_once` at a time, keeping the order.
pub(crate) fn check_all<T: Sync, R: Send>(jobs: &[T], at_once: usize, look: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new(jobs.iter().map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..at_once.clamp(1, jobs.len().max(1)) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(job) = jobs.get(i) else { break };
                    let result = look(job);
                    results.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(result);
                }
            });
        }
    });
    results.into_inner().unwrap_or_else(|e| e.into_inner()).into_iter().map(|r| r.expect("every job ran")).collect()
}

/// A workspace request to list machines, and to check them when `check` is set.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    source: Inventory,
    #[serde(default)]
    check: bool,
    #[serde(default)]
    include_shared: bool,
    select_tag: Option<String>,
}

impl From<Request> for Query {
    fn from(r: Request) -> Self {
        Query {
            from: r.source,
            check: r.check,
            include_shared: r.include_shared,
            select_tag: r.select_tag,
            only: None,
            work_dir: None,
        }
    }
}

/// What to list, and whether to look at the machines over SSH.
pub(crate) struct Query {
    pub(crate) from: Inventory,
    pub(crate) check: bool,
    pub(crate) include_shared: bool,
    pub(crate) select_tag: Option<String>,
    /// Look only at these devices, by device name or host.
    pub(crate) only: Option<Vec<String>>,
    pub(crate) work_dir: Option<String>,
}

fn matches(found: &Found, name: &str) -> bool {
    found.device.eq_ignore_ascii_case(name) || found.host.eq_ignore_ascii_case(name)
}

/// List the machines, check the eligible ones that are not yet targets and
/// suggest a target for each. Only the member runs this.
pub(crate) fn find(query: &Query) -> Result<Json> {
    ensure!(!crate::identity::agent::present(), Hint("Only a member may discover destinations."));
    let tag = query.select_tag.as_deref().unwrap_or(tailnet::SELECT_TAG);
    ensure!(valid_select_tag(tag), Hint("Choose an ACL tag such as tag:crosstown."));
    if let Some(dir) = &query.work_dir {
        super::check_work_dir(dir)?;
    }
    let (found, _) = inventory(query.from, query.include_shared)?;
    let existing = super::with_config(false, |_, raw| Ok(Existing::read(raw)))
        .map_err(|_| Hint("Fix the configuration file before adding targets."))?;
    let mut taken = existing.names.clone();
    let wanted = |f: &Found| {
        f.skip.is_none()
            && existing.target(f).is_none()
            && query.only.as_ref().is_none_or(|names| names.iter().any(|n| matches(f, n)))
    };
    let jobs: Vec<(&str, &[String])> =
        found.iter().filter(|f| query.check && wanted(f)).map(|f| (f.host.as_str(), f.host_keys.as_slice())).collect();
    let mut surveys: BTreeMap<&str, Survey> = jobs
        .iter()
        .map(|(host, _)| *host)
        .zip(check_all(&jobs, AT_ONCE, |(host, keys)| crate::kind::ssh::survey(host, keys, CHECK_LIMIT)))
        .collect();
    let mut machines = Vec::new();
    let (mut eligible, mut new) = (0, 0);
    for f in &found {
        let configured = existing.target(f);
        if f.skip.is_none() {
            eligible += 1;
            new += usize::from(configured.is_none());
        }
        let check = surveys.remove(f.host.as_str());
        let suggested = (f.skip.is_none() && configured.is_none()).then(|| {
            let reachable = check.as_ref().is_none_or(|c| c.status == "reachable");
            let mut s = json!({"name":suggest_name(f, &mut taken),"tags":carried(&f.tags),
                "selected":reachable && f.tags.iter().any(|t| t == tag)});
            if let Some(c) = check.as_ref().filter(|c| c.status == "reachable") {
                s["slots"] = suggest_slots(c.cpus, c.memory_bytes).into();
                let dir = query
                    .work_dir
                    .clone()
                    .or_else(|| c.home.as_deref().map(|home| format!("{}/{WORK_DIR}", home.trim_end_matches('/'))));
                if let Some(dir) = dir.filter(|d| super::check_work_dir(d).is_ok()) {
                    s["work_dir"] = dir.into();
                }
            }
            s
        });
        let mut machine = json!({
            "device":f.device,"host":f.host,"hostname":f.hostname,"os":f.os,"online":f.online,"last_seen":f.last_seen,
            "tags":f.tags,"tailscale_ssh":f.tailscale_ssh,"shared":f.shared,"skip":f.skip,
            "configured":configured,"check":check,"suggested":suggested,
        });
        // Leave out what is unknown or does not apply.
        if let Some(fields) = machine.as_object_mut() {
            fields.retain(|_, v| !v.is_null());
        }
        machines.push(machine);
    }
    Ok(json!({"version":1,"source":query.from,"select_tag":tag,"found":eligible,"new":new,"machines":machines}))
}

/// How many eligible tailnet machines there are and how many are not yet
/// targets, from the workspace's periodic reading. Never opens SSH.
pub(crate) fn summary(raw: &str) -> Option<Json> {
    let devices = tailnet::watched()?;
    let existing = Existing::read(raw);
    let eligible: Vec<Found> = devices.into_iter().filter(|d| d.skip.is_none()).map(Found::from).collect();
    let new = eligible.iter().filter(|f| existing.target(f).is_none()).count();
    Some(json!({"found":eligible.len(),"new":new}))
}

/// One chosen machine, as the member reviewed it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pick {
    pub(crate) host: String,
    pub(crate) name: String,
    pub(crate) platform: String,
    pub(crate) work_dir: String,
    pub(crate) slots: Option<u32>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
}

/// The targets for the chosen machines, checked against a fresh listing.
/// Host keys come from that listing, never from the request.
pub(super) fn change(from: Inventory, include_shared: bool, picks: Vec<Pick>) -> Result<Change> {
    ensure!(!picks.is_empty() && picks.len() <= 256, Hint("Choose between 1 and 256 machines."));
    let (found, source) = inventory(from, include_shared).context(Hint("Source unavailable. Find machines again."))?;
    let existing = super::with_config(false, |_, raw| Ok(Existing::read(raw)))?;
    let mut entries = BTreeMap::new();
    let mut hosts = BTreeSet::new();
    for pick in picks {
        let f = found
            .iter()
            .find(|f| f.host.eq_ignore_ascii_case(&pick.host))
            .context(Hint("A machine is no longer listed. Find machines again."))?;
        ensure!(hosts.insert(f.host.clone()), Hint("Choose each machine once."));
        ensure!(existing.target(f).is_none(), Hint("A chosen machine is already a target."));
        ensure!(
            matches!(f.skip, None | Some("offline")),
            Hint("Choose online Linux or macOS machines from your own tailnet.")
        );
        ensure!(
            WORKER_PLATFORMS.contains(&pick.platform.as_str())
                && f.os.as_ref().is_none_or(|os| pick.platform.starts_with(&format!("{os}-"))),
            Hint("Check each machine before adding it, then choose a listed platform.")
        );
        ensure!(literal(&pick.name) && pick.name.len() <= 64, Hint("Choose a short, unique target name."));
        let slots = pick.slots.unwrap_or(1);
        ensure!((1..=65536).contains(&slots), Hint("Choose 1 to 65536 slots."));
        let mut body = super::ssh(&f.host, &pick.work_dir)?;
        let (os, arch) = pick.platform.split_once('-').context("invalid platform")?;
        body.insert("os".into(), os.into());
        body.insert("arch".into(), arch.into());
        let mut tags = Vec::new();
        for tag in pick.tags {
            ensure!(
                super::connections::custom_tag(&tag) && !tags.contains(&tag),
                Hint("Use distinct tags like render, sim:ios or sdk=16.10.")
            );
            tags.push(tag);
        }
        if !tags.is_empty() {
            body.insert("tags".into(), Value::try_from(tags)?);
        }
        if !f.host_keys.is_empty() {
            body.insert("host_keys".into(), Value::try_from(f.host_keys.clone())?);
        }
        body.insert("catalog".into(), if from == Inventory::Tailnet { "tailscale" } else { "ssh" }.into());
        body.insert("slots".into(), i64::from(slots).into());
        body.insert("auto".into(), false.into());
        if entries.insert(pick.name, body).is_some() {
            bail!(Hint("Choose a different name for each machine."));
        }
    }
    Ok(Change { entries, provider: None, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(device: &str, hostname: &str) -> Found {
        Found {
            device: device.into(),
            host: format!("{device}.tail.example"),
            hostname: hostname.into(),
            os: Some("linux".into()),
            online: Some(true),
            last_seen: None,
            tags: vec![],
            tailscale_ssh: false,
            shared: false,
            skip: None,
            host_keys: vec![],
            addresses: vec!["100.64.0.9".into()],
        }
    }

    #[test]
    fn slots_follow_cores_and_memory_within_one_to_eight() {
        const GIB: u64 = 1 << 30;
        assert_eq!(suggest_slots(None, None), 1);
        assert_eq!(suggest_slots(Some(2), Some(4 * GIB)), 1);
        assert_eq!(suggest_slots(Some(8), Some(64 * GIB)), 2);
        assert_eq!(suggest_slots(Some(32), Some(16 * GIB)), 2);
        assert_eq!(suggest_slots(Some(128), Some(1024 * GIB)), 8);
        assert_eq!(suggest_slots(Some(16), None), 1);
    }

    #[test]
    fn names_come_from_the_hostname_and_never_repeat() {
        let mut taken = BTreeSet::from(["studio".to_owned(), "build-box".to_owned()]);
        assert_eq!(suggest_name(&found("studio", "Studio"), &mut taken), "studio-2");
        assert_eq!(suggest_name(&found("studio-1", "studio"), &mut taken), "studio-3");
        assert_eq!(suggest_name(&found("build", "Build Box!"), &mut taken), "build-box-2");
        assert_eq!(suggest_name(&found("x", "  "), &mut taken), "x");
        assert_eq!(suggest_name(&found("auto", "auto"), &mut taken), "auto-2");
        assert_eq!(suggest_name(&found("mini", "Matt’s Mac mini"), &mut taken), "matt-s-mac-mini");
    }

    #[test]
    fn acl_tags_lose_their_prefix_and_reserved_names() {
        let tags = ["tag:crosstown", "tag:gpu", "tag:os", "tag:crosstown", "group:x", "tag:sim:ios"].map(String::from);
        assert_eq!(carried(&tags), ["crosstown", "gpu", "sim:ios"]);
        assert!(valid_select_tag("tag:ci-builders"));
        assert!(!valid_select_tag("crosstown") && !valid_select_tag("tag:-x") && !valid_select_tag("tag:a b"));
    }

    #[test]
    fn configured_destinations_match_by_host_or_tailnet_address() {
        let raw = "[targets.box]\nkind='ssh'\nhost='me@Studio.tail.example.'\nwork_dir='/w'\n\
                   [targets.ip]\nkind='ssh'\nhost='100.64.0.9'\nwork_dir='/w'\n[groups.fast]\ntargets=['box']\n";
        let existing = Existing::read(raw);
        assert_eq!(existing.target(&found("studio", "s")).map(String::as_str), Some("box"));
        let mut other = found("other", "o");
        assert_eq!(existing.target(&other).map(String::as_str), Some("ip"));
        other.addresses.clear();
        assert_eq!(existing.target(&other), None);
        assert!(existing.names.contains("fast"));
    }

    #[test]
    fn checks_run_in_parallel_without_passing_the_cap() {
        let running = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let jobs: Vec<usize> = (0..20).collect();
        let out = check_all(&jobs, 8, |n| {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(40));
            running.fetch_sub(1, Ordering::SeqCst);
            n * 2
        });
        assert_eq!(out, jobs.iter().map(|n| n * 2).collect::<Vec<_>>());
        let peak = peak.load(Ordering::SeqCst);
        assert!((2..=8).contains(&peak), "peak {peak}");
        assert!(check_all(&Vec::<u8>::new(), 8, |_| 0).is_empty());
    }
}
