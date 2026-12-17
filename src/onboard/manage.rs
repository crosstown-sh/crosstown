//! Manage only destinations that round-trip through the catalogue. A
//! descriptive catalogue tag alone is never permission to discard settings.
use super::{
    Change, Config, Hint, Options, Table, Value, config,
    connections::{self, Setup},
};
use crate::{
    identity::{self, Authority, agent},
    state::{State, write_atomic},
    time,
};
use anyhow::{Context, Result, ensure};
use clap::Args;
use ring::{digest, hmac};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, fs, path::Path};
use subtle::ConstantTimeEq;

type Fields = BTreeMap<String, String>;

const CUSTOM: Hint = Hint("This connection has custom or shared settings. Edit its configuration file directly.");
const BUSY: Hint =
    Hint("This connection has queued, running or unsettled work. Finish or reconcile it before changing settings.");
const STALE: Hint = Hint("Settings changed. Reopen the connection and review again.");

// The same field boundary applies to the member UI, CLI and agent requests.
// Everything else belongs to the account, including its credential source,
// allowance, machine trust policy, adapter executable and provider tags.
const TARGET_FIELDS: &[&str] = &[
    "repo",
    "branch",
    "runs_on",
    "project",
    "definition_id",
    "image",
    "offer",
    "user",
    "work_dir",
    "platform",
    "minimum_minutes",
    "minute_rate",
    "max_job_minutes",
    "warm",
    "warm_hours",
    "tags",
    "slots",
    "placement",
];
const LOCKED: Hint = Hint("This setting belongs to the shared provider. Change only the target settings.");

struct Saved {
    origin: String,
    peers: Vec<String>,
    setup: Setup,
    provider: Option<String>,
    /// Host keys copied from the tailnet. An edit keeps them as they are.
    pins: Option<Value>,
}

fn scalar(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::to_owned)
        .or_else(|| v.as_integer().map(|n| n.to_string()))
        .or_else(|| v.as_float().map(|n| n.to_string()))
}

impl Saved {
    fn read(cfg: &Config, table: &Table, name: &str) -> Result<Self> {
        let mut saved = Self::read_one(cfg, table, name)?;
        if let Some(id) = &saved.provider {
            for (peer, t) in &cfg.targets {
                if peer == name || t.provider_key() != id {
                    continue;
                }
                // A hand-written target in this pool keeps management off.
                let other = Self::read_one(cfg, table, peer)?;
                ensure!(
                    other.origin == saved.origin
                        && other.setup.service == saved.setup.service
                        && other.setup.fields.get("included_minutes") == saved.setup.fields.get("included_minutes")
                        && other.setup.fields.get("auth") == saved.setup.fields.get("auth"),
                    CUSTOM
                );
                saved.peers.push(peer.clone());
            }
        }
        Ok(saved)
    }

    fn read_one(cfg: &Config, table: &Table, name: &str) -> Result<Self> {
        let target = cfg.target(name)?;
        let service = target.catalog.as_deref().context(CUSTOM)?;
        let spec =
            connections::catalog().iter().find(|s| s.id == service && s.kind == target.kind.name()).context(CUSTOM)?;
        let body = table.get("targets").and_then(|v| v.get(name)).and_then(Value::as_table).context(CUSTOM)?;
        let provider = body.get("provider").and_then(Value::as_str);
        let pool = provider.and_then(|id| table.get("providers")?.get(id));
        let origin = target.catalog_origin.as_deref().unwrap_or(name);
        ensure!(origin == name || (provider.is_some() && super::literal(origin) && origin.len() <= 64), CUSTOM);
        let app = pool.and_then(|p| p.get("github_app"));
        let login = pool.and_then(|p| p.get("login"));
        let oauth = login.and_then(|l| l.get("oauth"));
        let engine = pool.and_then(|p| p.get("machine").or_else(|| p.get("executor")).or_else(|| p.get("container")));
        let watchdog = engine.and_then(|e| e.get("watchdog"));
        let mut fields = Fields::new();
        for field in spec.fields() {
            let key = field["key"].as_str().context(CUSTOM)?;
            let value = match key {
                "power" => Some(if target.on_battery == Some(false) { "mains-only" } else { "any" }.into()),
                "slots" => Some(target.capacity().to_string()),
                "placement" => Some(if target.auto { "automatic" } else { "explicit" }.into()),
                "tags" => {
                    let preset = spec.runner_tags(body.get("runs_on").and_then(Value::as_str));
                    let extra = target.tags.strip_prefix(preset).unwrap_or(&target.tags);
                    (!extra.is_empty()).then(|| extra.join(","))
                }
                "provider_tags" => (!target.provider_tags.is_empty()).then(|| target.provider_tags.join(",")),
                "auth" => Some(
                    if app.is_some() {
                        "github-app"
                    } else if oauth.is_some() {
                        "oauth"
                    } else if login.is_some() {
                        "keychain"
                    } else if engine.and_then(|e| e.get("profile")).is_some() {
                        "profile"
                    } else if body.contains_key("token_command") {
                        "github-cli"
                    } else {
                        "environment"
                    }
                    .to_owned(),
                ),
                "platform" => Some(format!(
                    "{}-{}",
                    body.get("os").and_then(Value::as_str).context(CUSTOM)?,
                    body.get("arch").and_then(Value::as_str).context(CUSTOM)?
                )),
                "host_keys" => Some(
                    if engine.and_then(|e| e.get("pinned_ssh")).and_then(Value::as_bool) == Some(true) {
                        "provider"
                    } else {
                        "known-hosts"
                    }
                    .into(),
                ),
                "watchdog" => Some(if watchdog.is_some() { "required" } else { "off" }.into()),
                "watchdog_xtd" => watchdog.and_then(|w| w.get("xtd")).and_then(scalar),
                "watchdog_socket" => watchdog.and_then(|w| w.get("socket")).and_then(scalar),
                "warm" => Some(if target.warm == 1 { "one-slot" } else { "off" }.into()),
                "offer" => (!target.offer.is_empty()).then(|| connections::display_offers(target).join("|")),
                "adapter" => engine.and_then(|e| e.get("protocol")?.get(0)).and_then(scalar),
                "token_env" => login.and_then(|l| l.get(key)).and_then(scalar),
                "scopes" => oauth
                    .and_then(|o| o.get(key)?.as_array())
                    .filter(|a| !a.is_empty())
                    .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")),
                _ => body
                    .get(key)
                    .or_else(|| engine.and_then(|e| e.get(key)))
                    .or_else(|| app.and_then(|a| a.get(key)))
                    .or_else(|| oauth.and_then(|o| o.get(key)))
                    .and_then(scalar),
            };
            if let Some(v) = value {
                fields.insert(key.to_owned(), v);
            }
        }
        // A preset rate follows the selected size. Keep distinct operator
        // overrides visible in the editor until explicitly cleared.
        if spec.preset_rate(&fields).is_some_and(|r| Some(r) == target.minute_rate) {
            fields.remove("minute_rate");
        }
        let pins = body.get("host_keys").filter(|_| spec.kind == "ssh").cloned();
        let saved = Self {
            origin: origin.into(),
            peers: vec![],
            setup: Setup { service: service.to_owned(), name: name.to_owned(), fields },
            provider: provider.map(str::to_owned),
            pins,
        };
        let mut old = saved.change(&saved.setup).map_err(|_| CUSTOM)?;
        let mut expected = old.entries.remove(name).context(CUSTOM)?;
        // Earlier dashboard connections inherited the kind's capacity. Show
        // that effective count and make it explicit the next time we save.
        if !body.contains_key("slots") {
            expected.remove("slots");
        }
        // A connection saved before runner profiles contains no hardware
        // claims. Accept that exact old shape without trusting partial tags.
        if spec.kind == "github" && ["arch", "os", "tags"].iter().all(|k| !body.contains_key(*k)) {
            if !body.contains_key("minute_rate") {
                expected.remove("minute_rate");
            }
            for k in ["arch", "os", "tags"] {
                expected.remove(k);
            }
        }
        ensure!(expected == *body && old.provider.as_ref().map(|(_, v)| v) == pool.and_then(Value::as_table), CUSTOM);
        Ok(saved)
    }

    fn change(&self, setup: &Setup) -> Result<Change> {
        let mut change = setup.change()?;
        if let Some(pins) = &self.pins {
            change.entries.get_mut(&setup.name).context(CUSTOM)?.insert("host_keys".into(), pins.clone());
        }
        // Reconstruct the provider independently using the name that created
        // it. It must still match the entire stored table in read_one.
        if self.origin != setup.name {
            let mut original = setup.clone();
            original.name.clone_from(&self.origin);
            let (id, _) = original.change()?.provider.context(CUSTOM)?;
            change.provider.as_mut().context(CUSTOM)?.0.clone_from(&id);
            let body = change.entries.get_mut(&setup.name).context(CUSTOM)?;
            body.insert("provider".into(), id.into());
            body.insert("catalog_origin".into(), self.origin.clone().into());
        }
        // Older GitHub presets used different provider names for keychain
        // and environment login. Never reset a pool when switching methods.
        if let (Some(id), Some((generated, _))) = (&self.provider, &mut change.provider)
            && id != generated
        {
            let name = &self.origin;
            ensure!(
                change.entries[&setup.name]["kind"].as_str() == Some("github")
                    && (*id == format!("ci-{name}") || *id == format!("{name}-login")),
                CUSTOM
            );
            generated.clone_from(id);
            change.entries.get_mut(&setup.name).context(CUSTOM)?.insert("provider".into(), id.clone().into());
        }
        Ok(change)
    }

    fn validate_request(&self, action: &Action) -> Result<()> {
        match action {
            Action::Edit { fields } => self.patched(fields, true, None).map(drop),
            Action::Reuse { name, fields } => self.patched(fields, true, Some(name)).map(drop),
            Action::Disconnect {} => Ok(()),
        }
    }

    fn defaults(&self, name: &str) -> Setup {
        let mut setup = self.setup.clone();
        setup.name = name.into();
        setup.fields.insert("slots".into(), "1".into());
        setup.fields.insert("placement".into(), "explicit".into());
        if let Some(warm) = setup.fields.get_mut("warm") {
            *warm = "off".into();
            setup.fields.remove("warm_hours");
        }
        setup
    }

    fn patched(&self, patch: &Fields, proposal: bool, reuse: Option<&str>) -> Result<Setup> {
        let mut setup = if let Some(name) = reuse {
            ensure!(self.provider.is_some(), Hint("Choose a catalogue connection with a provider."));
            ensure!(name != self.setup.name, Hint("Choose a new target name."));
            self.defaults(name)
        } else {
            self.setup.clone()
        };
        let specs = connections::catalog().iter().find(|s| s.id == setup.service).context(CUSTOM)?.fields();
        for (k, v) in patch {
            if reuse.is_some() || !self.peers.is_empty() {
                ensure!(TARGET_FIELDS.contains(&k.as_str()), LOCKED);
            }
            let spec = specs.iter().find(|s| s["key"] == *k).context(Hint("Choose a field from this service."))?;
            ensure!(!proposal || spec["member_only"] != true, Hint("Leave member-only fields for the dashboard."));
            if v.is_empty() && spec["optional"] == true {
                setup.fields.remove(k);
            } else {
                setup.fields.insert(k.clone(), v.clone());
            }
        }
        for spec in &specs {
            if let Some(when) = spec.get("when") {
                let k = spec["key"].as_str().context(CUSTOM)?;
                let trigger = when["key"].as_str().context(CUSTOM)?;
                if setup.fields.get(trigger).map(String::as_str) != when["value"].as_str() && !patch.contains_key(k) {
                    setup.fields.remove(k);
                }
            }
        }
        let change = self.change(&setup)?;
        if reuse.is_some() || !self.peers.is_empty() {
            ensure!(change.provider == self.change(&self.setup)?.provider, LOCKED);
        }
        ensure!(
            reuse.is_some() || setup.fields != self.setup.fields,
            Hint("Change at least one setting before reviewing.")
        );
        Ok(setup)
    }

    // Use parser spans for the managed sections. Preserve bytes outside
    // those sections, even comments, CRLF endings and quoted dotted keys.
    fn without(&self, raw: &str, mut expected: Table) -> Result<String> {
        let doc = toml_edit::Document::parse(raw).map_err(|_| CUSTOM)?;
        let mut spans = vec![];
        fn collect(t: &toml_edit::Table, spans: &mut Vec<std::ops::Range<usize>>) -> Result<()> {
            ensure!(!t.is_dotted(), CUSTOM);
            let mut span = t.span();
            for (_, item) in t.iter() {
                if let Some(child) = item.as_table() {
                    collect(child, spans)?;
                } else if let Some(group) = item.as_array_of_tables() {
                    // Each fallback has its own [[targets.NAME.fallback_offers]]
                    // header. Never consume other sections between them.
                    for child in group.iter() {
                        collect(child, spans)?;
                    }
                } else {
                    let range = span.as_mut().context(CUSTOM)?;
                    range.end = range.end.max(item.span().context(CUSTOM)?.end);
                }
            }
            if !t.is_implicit() {
                spans.push(span.context(CUSTOM)?);
            }
            Ok(())
        }
        for (section, id) in [
            ("targets", Some(&self.setup.name)),
            ("providers", self.provider.as_ref().filter(|_| self.peers.is_empty())),
        ] {
            let Some(id) = id else { continue };
            let t = doc.as_table().get(section).and_then(|v| v.get(id)).and_then(|v| v.as_table()).context(CUSTOM)?;
            collect(t, &mut spans)?;
            let group = expected.get_mut(section).and_then(Value::as_table_mut).context(CUSTOM)?;
            group.remove(id);
            if group.is_empty() && doc.as_table()[section].as_table().context(CUSTOM)?.is_implicit() {
                expected.remove(section);
            }
        }
        spans.sort_by_key(|r| r.start);
        let mut result = raw.to_owned();
        let mut end = raw.len();
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for mut r in spans {
            ensure!(raw.get(r.clone()).is_some_and(|s| s.starts_with('[')), CUSTOM);
            // Include the line ending generated by TOML serialization. Join
            // adjacent managed sections but never consume a neighbour's text.
            if raw[r.end..].starts_with("\r\n") {
                r.end += 2;
            } else if raw[r.end..].starts_with('\n') {
                r.end += 1;
            }
            if let Some(last) = ranges.last_mut() {
                ensure!(last.end <= r.start, CUSTOM);
                if raw[last.end..r.start].trim().is_empty() {
                    last.end = r.end;
                    continue;
                }
            }
            ranges.push(r);
        }
        for (index, mut r) in ranges.into_iter().enumerate().rev() {
            ensure!(r.end <= end, CUSTOM);
            if raw[..r.start].ends_with("\n\n") {
                // Only the first block may own the two newlines appended by
                // setup. If another section splits an offer list, preserve
                // that section's terminating newline even at end of file.
                let prefix = &raw[..r.start - 2];
                r.start -= if prefix.is_empty()
                    || prefix.ends_with('\n')
                    || (index == 0 && (r.end == raw.len() || raw[r.end..].starts_with('\n')))
                {
                    2
                } else {
                    1
                };
            }
            end = r.start;
            result.replace_range(r, "");
        }
        ensure!(toml::from_str::<Table>(&result).is_ok_and(|t| t == expected), CUSTOM);
        Ok(result)
    }
}

fn signature(key: &hmac::Key, chunks: &[&[u8]]) -> String {
    let mut mac = hmac::Context::with_key(key);
    mac.update(b"crosstown/manage/v1\0");
    for chunk in chunks {
        mac.update(&(chunk.len() as u64).to_be_bytes());
        mac.update(chunk);
    }
    identity::hex(mac.sign().as_ref())
}

// A restricted client can learn which settings it may propose without
// seeing account details, member paths or names outside its target grant.
pub(super) fn reuse_summary(cfg: &Config, table: &Table, name: &str, member: bool) -> Option<Json> {
    let saved = Saved::read(cfg, table, name).ok()?;
    let provider = saved.provider?;
    let spec = connections::catalog().iter().find(|s| s.id == saved.setup.service)?;
    let keys = spec
        .fields()
        .into_iter()
        .filter(|f| member || f["member_only"] != true)
        .filter_map(|f| f["key"].as_str().map(str::to_owned))
        .filter(|k| TARGET_FIELDS.contains(&k.as_str()))
        .collect::<Vec<_>>();
    let mut summary = json!({"fields":keys});
    if member {
        summary["provider"] = provider.into();
        summary["shared_with"] = json!(saved.peers);
    }
    Some(summary)
}

pub(crate) fn describe(key: &hmac::Key, cfg: &Config, table: &Table, raw: &str, name: &str) -> Option<Json> {
    let saved = Saved::read(cfg, table, name).ok()?;
    let mut info = json!({"setup":saved.setup,"revision":signature(key,&[raw.as_bytes(),name.as_bytes()])});
    if let Some(id) = &saved.provider {
        info["pool"] = json!({"provider":id,"peers":saved.peers,"target_fields":TARGET_FIELDS,
            "defaults":saved.defaults("").fields});
    }
    Some(info)
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Action {
    Edit {
        fields: Fields,
    },
    Reuse {
        name: String,
        #[serde(default)]
        fields: Fields,
    },
    Disconnect {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    target: String,
    revision: String,
    change: Action,
}

#[derive(Args)]
pub struct OptionsCli {
    /// Configured target name
    target: String,
    /// Save the change. Omit to review only
    #[arg(long, conflicts_with = "request")]
    apply: bool,
    /// Leave a request for member review
    #[arg(long)]
    pub request: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct Edit {
    #[command(flatten)]
    pub options: OptionsCli,
    /// One field to change, repeat as needed
    #[arg(long = "set", value_name = "KEY=VALUE", required = true)]
    fields: Vec<String>,
}

#[derive(Args)]
pub struct Reuse {
    #[command(flatten)]
    pub options: OptionsCli,
    /// Name for the new target on the same provider
    name: String,
    /// Override a target setting, repeat as needed
    #[arg(long = "set", value_name = "KEY=VALUE")]
    fields: Vec<String>,
}

fn transact(
    state: &State,
    name: &str,
    action: &Action,
    apply: bool,
    review: Option<(&hmac::Key, &str, Option<&str>)>,
) -> Result<Json> {
    ensure!(!agent::present(), "requires a member credential");
    let path = config::config_path();
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let dir = apply.then(|| super::lock_dir(parent)).transpose()?;
    let raw = super::read(&path)?.context("missing configuration")?;
    if let Some((key, revision, _)) = review {
        let current = signature(key, &[raw.as_bytes(), name.as_bytes()]);
        ensure!(bool::from(current.as_bytes().ct_eq(revision.as_bytes())), STALE);
    }
    let cfg = super::console_config(path.clone(), &raw)?;
    let table: Table = toml::from_str(&raw)?;
    let saved = Saved::read(&cfg, &table, name)?;
    let destination = match action {
        Action::Reuse { name, .. } => name.as_str(),
        _ => name,
    };
    let opts = Options { slots: None, tags: vec![], auto: false, dry_run: true, json: true };
    let provider = saved.provider.as_deref();
    let login = cfg.target(name)?.login.as_ref();
    let _roster = apply
        .then(|| state.try_lock("identity.lock")?.context(Hint("Agent permissions are changing. Review again.")))
        .transpose()?;
    let auth = Authority::open(state)?;
    let affected =
        auth.active_grants().filter(|g| g.allows(destination)).map(|g| (&g.key, &g.name)).collect::<BTreeMap<_, _>>();
    let (next, updated) = match action {
        Action::Reuse { name: new, fields } => {
            let setup = saved.patched(fields, false, Some(new))?;
            ensure!(
                affected.is_empty() && !cfg.agents.values().any(|g| g.targets.contains(new)),
                Hint("Choose a new name without existing agent grants.")
            );
            let mut change = saved.change(&setup)?;
            // Never write a second provider or modify the existing target.
            let (next, _) = super::append(&raw, &mut change.entries, None, &opts, false)?;
            (next, Some(setup))
        }
        Action::Edit { fields } => {
            let setup = saved.patched(fields, false, None)?;
            let mut change = saved.change(&setup)?;
            let rest = saved.without(&raw, table)?;
            let next = if saved.peers.is_empty() {
                // A group can still refer to this name in rest.
                let (section, _) = super::append("", &mut change.entries, change.provider, &opts, false)?;
                format!("{rest}{}{section}", if rest.is_empty() { "" } else { "\n\n" })
            } else {
                super::append(&rest, &mut change.entries, None, &opts, false)?.0
            };
            ensure!(
                toml::from_str::<Table>(&next)? != toml::from_str::<Table>(&raw)?,
                Hint("These settings are unchanged.")
            );
            (next, Some(setup))
        }
        Action::Disconnect {} => {
            ensure!(
                affected.is_empty() && !cfg.agents.values().any(|g| g.targets.iter().any(|t| t == name)),
                Hint("Remove the target from agent grants and templates before disconnecting.")
            );
            (saved.without(&raw, table)?, None)
        }
    };
    let next_cfg = Config::parse_for_console(&next, true).map_err(|_| {
        Hint("Other settings depend on this target. Check groups, intercept rules and provider references.")
    })?;
    let next_login = next_cfg.targets.get(destination).and_then(|t| t.login.as_ref());
    let retained =
        login.filter(|l| saved.peers.is_empty() && !next_login.is_some_and(|next| next.same(l))).map(|l| &l.provider);
    let mut result = json!({"version":1,"target":destination,"config":path,"written":apply,"before":saved.setup,"after":updated,
        "provider":provider,"retained_login":retained,"login":next_login.map(|l|l.summary()),"agents":affected.values().collect::<Vec<_>>()});
    let mut shared_with = saved.peers.clone();
    if matches!(action, Action::Reuse { .. }) {
        shared_with.push(name.to_owned());
    }
    if !shared_with.is_empty() {
        result["shared_with"] = json!(shared_with);
    }
    if let Some(target) = next_cfg.targets.get(destination)
        && next_cfg.intercept.permits(destination, target)
    {
        result["receives_overflow"] = true.into();
    }
    if let Some(new) = next_cfg.targets.get(destination)
        && matches!(new.kind, config::Kind::Github | config::Kind::Circleci)
    {
        result["runner"] =
            json!({"previous_rate":cfg.target(name)?.rate(),"minute_rate":new.rate(),"tags":new.all_tags()});
    }
    if let Some(target) = next_cfg.targets.get(destination)
        && let Some(details) = super::adapter::review(destination, target)
    {
        result["adapter_limits"] = details;
    }
    if let Some((key, _, expected)) = review {
        let signed = signature(
            key,
            &[
                raw.as_bytes(),
                name.as_bytes(),
                &serde_json::to_vec(action)?,
                next.as_bytes(),
                &serde_json::to_vec(&affected)?,
            ],
        );
        if let Some(expected) = expected {
            ensure!(bool::from(signed.as_bytes().ct_eq(expected.as_bytes())), STALE);
        }
        result["revision"] = signed.into();
    }
    if let Some(dir) = dir {
        // These are nonblocking, in particular when an OAuth callback owns
        // the provider lock and is about to acquire the directory lock.
        let _check =
            state.try_lock(&format!("checked-{name}.lock"))?.context(Hint("A connection check is in progress."))?;
        let _probe =
            state.try_lock(&format!("capacity/{name}.lock"))?.context(Hint("A target check is in progress."))?;
        let _pool = if cfg.target(name)?.warm > 0 {
            Some(
                state
                    .try_lock(&format!("warm-{name}.lock"))?
                    .context(Hint("Stop the warm pool supervisor before changing this connection."))?,
            )
        } else {
            None
        };
        let _login = provider
            .map(|p| state.try_lock(&format!("login-{p}.lock"))?.context(Hint("A sign-in is in progress.")))
            .transpose()?;
        let _queue = state.queue_lock()?;
        // A reduction or removal must also check slots beyond the new limit.
        let capacity = cfg.target(name)?.capacity();
        ensure!(
            state.free_slots(name, capacity)?.len() == capacity as usize
                && !state.tickets()?.iter().any(|t| t.eligible.iter().any(|n| n == name))
                && !state.runs()?.iter().any(|m| m.is_live()
                    && (m.target.as_deref() == Some(name)
                        || m.ci.as_ref().is_some_and(|c| Some(c.provider.as_str()) == provider))),
            BUSY
        );
        super::persist(&path, &dir, Some(&raw), &next)?;
        crate::placement::invalidate(state, destination);
    }
    Ok(result)
}

pub(crate) fn console(state: &State, key: &hmac::Key, body: &[u8], expected: Option<&str>) -> Result<Json> {
    let req: Request = serde_json::from_slice(body).context(Hint("Check the connection change."))?;
    transact(state, &req.target, &req.change, expected.is_some(), Some((key, &req.revision, expected)))
}

#[derive(Serialize, Deserialize)]
struct Pending {
    target: String,
    change: Action,
    binding: String,
    expires: u64,
}

fn binding(cfg: &Config, raw: &str) -> Result<String> {
    let mut hash = digest::Context::new(&digest::SHA256);
    hash.update(std::path::absolute(&cfg.path)?.as_os_str().as_encoded_bytes());
    hash.update(&[0]);
    hash.update(raw.as_bytes());
    Ok(identity::hex(hash.finish().as_ref()))
}

fn propose(state: &State, name: &str, action: Action) -> Result<Json> {
    let grant = agent::current(state)?;
    let key = grant.as_ref().map_or("member", |g| g.key.as_str());
    super::with_config(false, |cfg, raw| {
        let visible = crate::ops::target_report(cfg, state, &[])?;
        ensure!(visible.iter().any(|t| t["name"] == name), "target unavailable");
        if let Action::Reuse { name: new, .. } = &action {
            ensure!(!visible.iter().any(|t| t["name"] == *new), "target already configured, choose another name");
        }
        let saved = Saved::read(cfg, &toml::from_str(raw)?, name)?;
        saved.validate_request(&action)?;
        let pending =
            Pending { target: name.into(), change: action, binding: binding(cfg, raw)?, expires: time::now_s() + 3600 };
        write_atomic(&state.root.join(format!("manage-request-{key}.json")), &serde_json::to_vec(&pending)?)?;
        Ok(json!({"version":1,"status":"pending_review","target":name,"expires":pending.expires,"written":false}))
    })
}

pub(crate) fn requests(state: &State, cfg: &Config, raw: &str, table: &Table) -> Result<Vec<Json>> {
    let auth = Authority::open(state)?;
    let current = binding(cfg, raw)?;
    let mut owners = vec![("member", "Local client", None)];
    owners.extend(auth.active_grants().map(|g| (g.key.as_str(), g.name.as_str(), Some(g))));
    let mut result = vec![];
    for (key, from, grant) in owners {
        let Ok(bytes) = fs::read(state.root.join(format!("manage-request-{key}.json"))) else { continue };
        let Ok(p) = serde_json::from_slice::<Pending>(&bytes) else { continue };
        if p.binding != current || p.expires <= time::now_s() || grant.is_some_and(|g| !g.allows(&p.target)) {
            continue;
        }
        let Ok(saved) = Saved::read(cfg, table, &p.target) else { continue };
        if saved.validate_request(&p.change).is_err() {
            continue;
        }
        result.push(json!({"target":p.target,"change":p.change,"from":from,"expires":p.expires}));
    }
    Ok(result)
}

fn command(args: OptionsCli, change: Action) -> Result<i32> {
    let state = State::open()?;
    let name = &args.target;
    let result = if args.request {
        propose(&state, name, change.clone())?
    } else {
        transact(&state, name, &change, args.apply, None)?
    };
    if args.json {
        println!("{result}");
    } else if args.request {
        println!("Open xt ui --connections to review the request for {name}.");
    } else {
        let verb = if result["after"].is_null() { "Disconnect" } else { "Edit" };
        let config = result["config"].as_str().unwrap_or_default();
        if let Action::Reuse { name: new, .. } = &change {
            println!("Add {new} using the provider from {name} in {config}");
        } else {
            println!("{verb} {name} in {config}");
        }
        if let Some(peers) = result["shared_with"].as_array() {
            println!(
                "  Provider {} stays with {}",
                result["provider"],
                peers.iter().filter_map(Json::as_str).collect::<Vec<_>>().join(", ")
            );
            if let Some(minutes) = result["before"]["fields"]["included_minutes"].as_str() {
                println!("  One shared allowance of {minutes} included minutes. Existing usage still counts.");
            }
        }
        if let Some(fields) = result["after"]["fields"].as_object() {
            let old = &result["before"]["fields"];
            for (k, v) in fields {
                if matches!(change, Action::Reuse { .. }) && TARGET_FIELDS.contains(&k.as_str()) {
                    println!("  {k}  {v}");
                } else if &old[k] != v {
                    println!("  {k}  {} → {}", old[k], v);
                    if k == "offer" && v.as_str().is_some_and(|s| s.contains('|')) {
                        println!("  {}", connections::OFFER_CHECK);
                    }
                }
            }
            for k in old.as_object().context("missing settings")?.keys().filter(|k| !fields.contains_key(*k)) {
                println!("  {k}  removed");
            }
        }
        if let Some(details) = result.get("adapter_limits") {
            super::adapter::print(details);
        }
        if let Some(runner) = result.get("runner") {
            println!(
                "  Included minutes per runner minute  {} → {}  Tags {}",
                runner["previous_rate"], runner["minute_rate"], runner["tags"]
            );
        }
        if result["receives_overflow"] == true {
            println!("  Worker overflow is on for this target. Eligible commands can send source to this destination.");
        }
        for user in result["agents"].as_array().into_iter().flatten() {
            println!("  Retains access for {user}");
        }
        if let Some(id) = result["retained_login"].as_str()
            && !args.apply
        {
            println!(
                "The previous credential for {id} stays in its store. Use xt login {id} --forget before changing settings if needed."
            );
        }
        if args.apply {
            println!("Configuration saved. History and provider resources are unchanged.");
        } else {
            println!("No changes made. Repeat with --apply to save.");
        }
    }
    Ok(0)
}

pub fn reuse(args: Reuse) -> Result<i32> {
    command(args.options, Action::Reuse { name: args.name, fields: connections::parse_fields(args.fields)? })
}

pub fn edit(args: Edit) -> Result<i32> {
    command(args.options, Action::Edit { fields: connections::parse_fields(args.fields)? })
}
pub fn disconnect(args: OptionsCli) -> Result<i32> {
    command(args, Action::Disconnect {})
}
