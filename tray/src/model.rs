//! Keep the native surface small. Command lines, tokens, logs and secret
//! names belong in the private workspace, never on the lock screen.
use crate::api::{hex, valid_id};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Action {
    Workspace,
    Run(String),
    Review(String),
    Setup,
    Connections,
    FindMachines,
    Probes,
    LoginQueue,
    Billing,
    #[cfg(any(all(target_os = "linux", target_arch = "x86_64"), test))]
    Lending(crate::runtime::lending::Choice),
    Switch {
        enable: bool,
        revision: String,
    },
    EndAccess,
    #[cfg(target_os = "macos")]
    CopyTerminalSetup,
    #[cfg(unix)]
    XtLink(bool),
    #[cfg(unix)]
    Update(Option<String>),
    Refresh,
    Quit,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Item {
    Info(String),
    Link(String, Action),
    Group(String, Vec<Item>),
    Rule,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct View {
    pub title: String,
    pub items: Vec<Item>,
    pub pending: BTreeSet<(String, String)>,
}

fn label(value: &Value) -> String {
    // Strip accelerator markers and invisible direction overrides from
    // untrusted display names before passing them to a native toolkit.
    let mut chars = value
        .as_str()
        .unwrap_or("—")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c,'&'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'));
    let mut s: String = chars.by_ref().take(36).collect();
    if chars.next().is_some() {
        s.push('…');
    }
    s
}
fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn memory(t: &Value) -> String {
    match t["reading"]["free_memory_bytes"].as_u64() {
        Some(n) => format!(" · {:.1} GiB free", n as f64 / 1073741824.0),
        None => String::new(),
    }
}
fn billing_period(v: &Value) -> String {
    match v["minimum_minutes"].as_u64() {
        None | Some(0) => String::new(),
        Some(m) if m.is_multiple_of(60) => format!(" · {}h minimum", m / 60),
        Some(m) => format!(" · {m}m minimum"),
    }
}

fn start_delay(t: &Value) -> String {
    if !t["hold"].is_null() || t["reading"]["worker_queue"]["draining"] == true || array(&t["free_slots"]).is_empty() {
        return String::new();
    }
    match t["startup"]["seconds"].as_u64() {
        None | Some(0) => String::new(),
        Some(n) if n >= 60 => format!(" · ~{}m startup", n.div_ceil(60)),
        Some(n) => format!(" · ~{n}s startup"),
    }
}

fn group(items: &mut Vec<Item>, name: &str, mut rows: Vec<Item>) {
    let n = rows.len();
    if n == 0 {
        return;
    }
    if n > 16 {
        rows.truncate(16);
        rows.push(Item::Link(format!("View all {n} in workspace…"), Action::Workspace));
    }
    items.push(Item::Group(format!("{name} · {n}"), rows));
}

impl View {
    pub fn disconnected() -> Self {
        Self {
            title: "Crosstown · Offline".into(),
            items: vec![
                Item::Info("Workspace unavailable".into()),
                Item::Link("Try again".into(), Action::Refresh),
                Item::Link("Quit Crosstown".into(), Action::Quit),
            ],
            pending: BTreeSet::new(),
        }
    }
    pub fn build(s: &Value, managed: bool, admin: bool, shims: Option<&Value>, message: Option<String>) -> Self {
        let mut pending = BTreeSet::new();
        let demo = s["demo"] == true;
        let targets = array(&s["targets"]);
        let mut local = BTreeSet::new();
        let mut fleet = vec![];
        let mut mem = String::new();
        for t in targets {
            let name = label(&t["name"]);
            let detail = if !t["hold"].is_null() {
                "held".to_string()
            } else if let Some(reason) = t["probe_failure"]["reason"].as_str() {
                match reason {
                    "helper_unavailable" => "xtd unavailable · xt doctor --ssh",
                    "unreachable" => "worker unreachable at last check",
                    _ => "worker check failed",
                }
                .into()
            } else if ((t["vm_image"].is_object() || t["worker_vm_image"].is_string())
                && t["reading"]["image_cached"] != true)
                || (t["capabilities"]["delivery"] == "worker"
                    && t["capabilities"]["trust"] == "own"
                    && t["reading"].is_null())
                || (t["wake"].is_object() && t["reading"].is_null())
                || (array(&t["capabilities"]["features"]).iter().any(|v| v == "worker_queue")
                    && t["reading"]["worker_queue"].is_null())
            {
                "availability unknown".into()
            } else if t["reading"]["worker_queue"]["draining"] == true {
                "draining".into()
            } else if t["owner_wait"].is_string() {
                label(&t["owner_wait"])
            } else if let Some(waiting) = t["reading"]["worker_queue"]["waiting"].as_u64() {
                format!(
                    "{}/{} slots free · {} waiting · {} offered",
                    array(&t["free_slots"]).len(),
                    t["slots"].as_u64().unwrap_or_default(),
                    waiting,
                    array(&t["reading"]["worker_queue"]["offered"]).len()
                )
            } else {
                format!("{}/{} slots free", array(&t["free_slots"]).len(), t["slots"].as_u64().unwrap_or_default())
            };
            let reading = memory(t);
            if t["capabilities"]["delivery"] == "in_place" {
                if let Some(id) = t["name"].as_str() {
                    local.insert(id);
                }
                mem = reading.clone();
            }
            fleet.push(Item::Info(format!("{name} · {detail}{reading}{}{}", start_delay(t), billing_period(t))));
        }
        let mut here = vec![];
        let mut away = vec![];
        let mut queue = vec![];
        let mut reviews = vec![];
        let mut joined = 0;
        let mut orphaned = 0;
        for run in array(&s["runs"]) {
            let Some(id) = run["id"].as_str().filter(|id| valid_id(id)) else { continue };
            if run["orphaned"] == true {
                orphaned += 1;
                continue;
            }
            let workspace = label(&run["workspace"]);
            let class = label(&run["class"]);
            let row = format!("{workspace} · {class}");
            let open = Action::Run(id.to_string());
            if run["state"] == "queued" {
                if let Some(revision) = run["review"]["revision"].as_str().filter(|v| hex(v)) {
                    let q = &run["review"]["request"];
                    if q["run"] == id {
                        pending.insert((id.to_string(), revision.to_string()));
                        let action =
                            if !demo && (managed || s["approvals"] == true) { Action::Review(id.into()) } else { open };
                        reviews.push(Item::Link(
                            format!("{workspace} → {} · Review…{}", label(&q["target"]), billing_period(q)),
                            action,
                        ));
                        continue;
                    }
                }
                queue.push(Item::Link(row, open));
            } else if run["state"] == "running" {
                if run["joined_to"].is_string() {
                    joined += 1;
                } else if run["target"].as_str().is_some_and(|t| local.contains(t)) {
                    here.push(Item::Link(row, open));
                } else {
                    away.push(Item::Link(format!("{row} → {}", label(&run["target"])), open));
                }
            }
        }
        let sessions = array(&s["leases"])
            .iter()
            .filter(|l| l["session"].is_string())
            .map(|l| Item::Link(format!("{} · {}", label(&l["session"]), label(&l["target"])), Action::Workspace))
            .collect();
        let total = here.len() + away.len();
        let heading = if demo { "Crosstown · Demo" } else { "Crosstown" };
        let title = format!("{heading} · {total} running · {} queued · {} pending", queue.len(), reviews.len());
        let mut items = vec![
            Item::Link(if demo { "Open demo workspace…" } else { "Open workspace…" }.into(), Action::Workspace),
            Item::Info(format!("{} here · {} elsewhere · {} queued", here.len(), away.len(), queue.len())),
        ];
        if !mem.is_empty() {
            items.push(Item::Info(format!("Memory{mem}")));
        }
        if joined > 0 {
            items.push(Item::Info(format!("Reusing a run · {joined}")));
        }
        if orphaned > 0 {
            items.push(Item::Info(format!("Check interrupted runs · {orphaned}")));
        }
        if let Some(text) = message {
            items.push(Item::Info(text));
        }
        // The workspace reads the tailnet every few minutes, never over SSH.
        if let Some(n) = s["tailnet"]["new"].as_u64().filter(|n| *n > 0 && !demo) {
            let text = format!("{n} new {} on your tailnet", if n == 1 { "machine" } else { "machines" });
            items.push(if managed || s["onboard"] == true {
                Item::Link(format!("{text}…"), Action::FindMachines)
            } else {
                Item::Info(text)
            });
        }
        items.push(Item::Rule);
        group(&mut items, "Spending requests", reviews);
        group(&mut items, "Running here", here);
        group(&mut items, "Running elsewhere", away);
        group(&mut items, "Queue", queue);
        group(&mut items, "Sessions", sessions);
        group(&mut items, "Targets", fleet);
        if let Some(pools) = s["spending"]["oracle"].as_object() {
            let balances = pools
                .iter()
                .filter_map(|(name, b)| {
                    let name = label(&Value::String(name.clone()));
                    let currency = label(&b["currency"]);
                    let left = b["remaining"].as_f64()?;
                    let charge = b["estimated_charge"].as_f64()?;
                    let basis = if b["source"] == "usage_api" { "estimated" } else { "list price" };
                    Some(Item::Link(
                        format!("{name} · {currency} {left:.2} left · {charge:.2} {basis}…"),
                        Action::Workspace,
                    ))
                })
                .collect();
            group(&mut items, "Oracle compute", balances);
        }
        if targets.is_empty() {
            items.push(Item::Info("No targets configured".into()));
        }
        items.push(Item::Rule);
        if !demo
            && targets.iter().any(|t| {
                t["probe"].is_object()
                    || (managed
                        && t["capabilities"]["trust"] == "own"
                        && array(&t["capabilities"]["features"]).iter().any(|f| f == "software"))
            })
        {
            items.push(Item::Link("Check targets…".into(), Action::Probes));
        }
        if !demo && (managed || s["onboard"] == true) {
            items.push(Item::Link("Connections…".into(), Action::Connections));
            items.push(Item::Link("Workspace setup and shims…".into(), Action::Setup));
            if let Some(shims) = shims
                && let Some(enabled) = shims["enabled"].as_bool()
                && let Some(revision) = shims["revision"].as_str().filter(|r| hex(r))
            {
                let action = if enabled { "disable" } else { "enable" };
                let text = if enabled { "Turn shims off" } else { "Turn shims on" };
                if array(&shims["actions"]).iter().any(|a| a == action) {
                    items.push(Item::Link(text.into(), Action::Switch { enable: !enabled, revision: revision.into() }));
                }
            }
        }
        if !demo && managed && cfg!(any(target_os = "macos", target_os = "linux")) {
            items.push(Item::Link("Local queue at login…".into(), Action::LoginQueue));
        }
        if !demo
            && managed
            && ["oracle", "allowances"].iter().any(|k| s["spending"][*k].as_object().is_some_and(|m| !m.is_empty()))
        {
            items.push(Item::Link("Refresh billing…".into(), Action::Billing));
        }
        if admin {
            items.push(Item::Link("End admin sessions".into(), Action::EndAccess));
        }
        items.push(Item::Link("Refresh".into(), Action::Refresh));
        items.push(Item::Link("Quit Crosstown".into(), Action::Quit));
        Self { title, items, pending }
    }
    pub fn describe(&self) {
        fn walk(items: &[Item], indent: &str) {
            for item in items {
                match item {
                    Item::Link(s, _) | Item::Info(s) => println!("{indent}{s}"),
                    Item::Group(title, children) => {
                        println!("{indent}{title}");
                        walk(children, "  ");
                    }
                    Item::Rule => (),
                }
            }
        }
        println!("{}", self.title);
        walk(&self.items, "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn compute_menu_separates_tenancies_and_marks_missing_credit() {
        let snapshot = json!({"spending":{"oracle":{
            "small":{"source":"usage_api","remaining":38,"estimated_charge":0,"currency":"GBP"},
            "other":{"source":"list_price","remaining":2.5,"estimated_charge":7.5,"currency":"EUR"}
        }}});
        let menu = format!("{:?}", View::build(&snapshot, true, false, None, None).items);
        assert!(menu.contains("Oracle compute · 2"));
        assert!(menu.contains("small · GBP 38.00 left · 0.00 estimated"));
        assert!(menu.contains("other · EUR 2.50 left · 7.50 list price"));
    }

    #[test]
    fn new_tailnet_machines_open_the_finder_only_for_a_member() {
        let s = json!({"demo":false,"targets":[],"runs":[],"tailnet":{"found":4,"new":2}});
        let link = Item::Link("2 new machines on your tailnet…".into(), Action::FindMachines);
        assert!(View::build(&s, true, false, None, None).items.contains(&link));
        let remote = View::build(&s, false, false, None, None).items;
        assert!(remote.contains(&Item::Info("2 new machines on your tailnet".into())));
        assert!(!remote.contains(&link));
        let one = json!({"targets":[],"tailnet":{"found":1,"new":1}});
        assert!(
            View::build(&one, true, false, None, None)
                .items
                .iter()
                .any(|i| *i == Item::Link("1 new machine on your tailnet…".into(), Action::FindMachines))
        );
        for quiet in [json!({"tailnet":{"found":3,"new":0}}), json!({}), json!({"demo":true,"tailnet":{"new":2}})] {
            let menu = format!("{:?}", View::build(&quiet, true, false, None, None).items);
            assert!(!menu.contains("tailnet"), "{menu}");
        }
    }

    #[test]
    fn snapshot_distinguishes_followers_reviews_private_data_and_capabilities() {
        let mut s = json!({"demo":false,"targets":[
        {"name":"broken","probe_failure":{"reason":"helper_unavailable"},"free_slots":[],"startup":{"seconds":12}},
        {"name":"sleeping","probe_failure":{"reason":"unreachable"},"free_slots":[]},
        {"name":"err","probe_failure":{"reason":"check_failed"},"free_slots":[]},
        {"name":"plain","capabilities":{"delivery":"worker","trust":"own"},"free_slots":[]},
        {"name":"standby","wake":{"relay":true},"free_slots":[]},
        {"name":"studio","capabilities":{"delivery":"in_place","trust":"own","features":["software"]},"slots":2,"free_slots":[2],"reading":{"free_memory_bytes":1073741824}},
        {"name":"guest","slots":1,"worker_vm_image":"private digest","free_slots":[],"reading":{"worker_queue":{"waiting":0,"offered":[]}}},
        {"name":"unknown","slots":1,"free_slots":[],"capabilities":{"features":["worker_queue"]}},
        {"name":"shared","slots":2,"free_slots":[],"reading":{"worker_queue":{"waiting":3,"offered":[1]}}},
        {"name":"studio2","slots":2,"free_slots":[],"reading":{"worker_queue":{"draining":true,"waiting":0,"offered":[]}}},
        {"name":"laptop","slots":2,"free_slots":[],"owner_wait":"waiting for mains power"},
        {"name":"rental","free_slots":[1],"slots":1,"startup":{"seconds":40},"minimum_minutes":1440},
        {"name":"ci","hold":"private reason","startup":{"seconds":12}}],
        "leases":[{"session":"dev","target":"studio"}],
        "runs":[
            {"id":"demo-0","state":"running","workspace":"lab","target":"studio","command":"private command"},
            {"id":"demo-1","state":"running","workspace":"remote","target":"ci"},
            {"id":"demo-2","state":"queued","workspace":"agent","review":{"revision":"ab".repeat(32),"request":{"run":"demo-2","target":"ci","minimum_minutes":18}}},
            {"id":"demo-3","state":"running","joined_to":"demo-1"},
            {"id":"demo-4","state":"queued","workspace":"malformed\n&name"}
        ]});
        let view = View::build(&s, true, false, None, None);
        assert_eq!(view.pending.len(), 1);
        let menu = format!("{:?}", view.items);
        for shown in [
            "1 here · 1 elsewhere · 1 queued",
            "1.0 GiB free",
            "Reusing a run · 1",
            "Sessions · 1",
            "malformedname",
            "ci · held",
            "rental · 1/1 slots free · ~40s startup · 24h minimum",
            "ci · Review… · 18m minimum",
            "broken · xtd unavailable · xt doctor --ssh",
            "sleeping · worker unreachable at last check",
            "err · worker check failed",
            "standby · availability unknown",
            "plain · availability unknown",
            "guest · availability unknown",
            "unknown · availability unknown",
            "shared · 0/2 slots free · 3 waiting · 1 offered",
            "studio2 · draining",
            "laptop · waiting for mains power",
            "Review(",
            "Check targets…",
        ] {
            assert!(menu.contains(shown), "{shown}");
        }
        assert!(!menu.contains("private"));
        assert!(!menu.contains("12s startup"));
        let attached = format!("{:?}", View::build(&s, false, false, None, None).items);
        assert!(!attached.contains("Probes"));
        s["demo"] = true.into();
        let demo = format!("{:?}", View::build(&s, true, false, None, None).items);
        assert!(!demo.contains("Review(") && !demo.contains("Setup") && !demo.contains("Probes"));
    }
}
