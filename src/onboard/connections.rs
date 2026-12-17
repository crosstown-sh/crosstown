//! The catalogue supplies defaults, never executable code or credentials.
//! All clients use the same typed fields and the existing atomic target writer.
use super::{Change, Hint, Options, Table, Value, config, literal, publish, ssh};
use crate::{
    external::driver::Name,
    identity::{Authority, agent},
    state::{State, write_atomic},
    time,
};
use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, fs};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Runner {
    label: String,
    description: String,
    /// Left out when the provider doesn't document it. Never guessed.
    #[serde(skip_serializing_if = "Option::is_none")]
    arch: Option<String>,
    os: String,
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minute_rate: Option<f64>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Inventory {
    #[default]
    Aliases,
    Tailnet,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Service {
    pub(super) id: String,
    title: String,
    category: String,
    summary: String,
    pub(super) kind: String,
    #[serde(default, skip_serializing)]
    pub(super) inventory: Inventory,
    #[serde(skip_serializing)]
    pub(super) cloud: Option<super::cloud::Cloud>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guidance: Option<String>,
    #[serde(default, skip_serializing)]
    profiles: Vec<Runner>,
    /// Options a runner label may carry after a slash: a flag such as
    /// `debug`, or `from=` for an option that takes a value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    runner_options: Vec<String>,
    /// A machine provider built into xt, in place of an adapter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) driver: Option<crate::external::driver::Name>,
}

/// The runner a label selects, without options after a slash.
fn base(label: &str) -> &str {
    label.split('/').next().unwrap_or(label)
}

/// Each boat size's rate, highest first: one rate covers every offer.
fn boat_rate(raw: &str) -> Option<f64> {
    raw.split('|')
        .map(|offer| offer.trim().strip_prefix("size=").and_then(crate::external::driver::size_rate))
        .try_fold(0.0_f64, |max, rate| Some(max.max(rate?)))
}

pub(super) fn catalog() -> &'static [Service] {
    static SERVICES: std::sync::LazyLock<Vec<Service>> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("catalog.json")).expect("invalid bundled connection catalogue")
    });
    &SERVICES
}

/// Never infer a particular cloud vendor from a generic transport.
pub(crate) fn catalog_key(t: &config::Target) -> &'static str {
    let kind = t.kind.name();
    let mut routes = catalog().iter().filter(|s| s.kind == kind);
    if let Some(id) = &t.catalog
        && let Some(s) = routes.clone().find(|s| s.id == *id)
    {
        return &s.id;
    }
    match (routes.next(), routes.next()) {
        (Some(only), None) => &only.id,
        _ => kind,
    }
}
impl Service {
    pub(super) fn default_rate(&self, label: &str) -> Option<f64> {
        self.profiles.iter().find(|p| p.label == base(label))?.minute_rate
    }

    /// The rate the selected runner or sizes imply when none is entered.
    pub(super) fn preset_rate(&self, values: &BTreeMap<String, String>) -> Option<f64> {
        match (values.get("runs_on"), self.driver) {
            (Some(label), _) => self.default_rate(label),
            (None, Some(Name::Boat)) => boat_rate(values.get("offer")?),
            _ => None,
        }
    }

    pub(super) fn runner_tags(&self, label: Option<&str>) -> &[String] {
        self.profiles.iter().find(|p| Some(p.label.as_str()) == label.map(base)).map_or(&[], |p| &p.tags)
    }

    /// A runner label and the options this service documents after a slash.
    fn runner_label(&self, label: &str) -> bool {
        let mut parts = label.split('/');
        let first = parts.next().unwrap_or_default();
        label.len() <= 128
            && segment(first)
            && parts.all(|option| match option.split_once('=') {
                None => self.runner_options.iter().any(|o| o == option),
                Some((key, value)) => {
                    self.runner_options.iter().any(|o| o.strip_suffix('=') == Some(key)) && segment(value)
                }
            })
    }

    pub(super) fn fields(&self) -> Vec<Json> {
        let field =
            |key: &str, label: &str, placeholder: &str| json!({"key":key,"label":label,"placeholder":placeholder});
        let local_path = |key: &str, label: &str, placeholder: &str| {
            let mut f = field(key, label, placeholder);
            f["member_only"] = true.into();
            f["local_path"] = true.into();
            f
        };
        let mut platform =
            json!({"key":"platform","label":"Worker platform","choices":crate::kind::ssh::WORKER_PLATFORMS});
        let (lookup, source) = match self.inventory {
            Inventory::Aliases => ("Choose an SSH alias", "~/.ssh/config"),
            Inventory::Tailnet => ("Choose a tailnet device", "tailscale status --json"),
        };
        if self.kind == "ssh" {
            platform["detected_by"] = json!("host");
        }
        let allowance = json!({"key":"included_minutes","label":"Confirmed included minutes for this pool","member_only":true,"default":"0"});
        let repo = field("repo", "Private runs repository", "owner/xt-runs");
        let rate = json!({"key":"minute_rate","label":"Included minutes per runner minute","placeholder":"1","optional":true,"member_only":true});
        let mut runner = json!({"key":"runs_on","label":"Runner label","placeholder":"Runner from your workflow","default":self.runner});
        if !self.profiles.is_empty() {
            runner["profiles"] = json!(self.profiles);
        }
        let mut fields = match self.kind.as_str() {
            "external" if self.driver == Some(Name::Aws) => vec![
                field("account", "Account label for your instances", "team-builds"),
                json!({"key":"offer","format":"offers","label":"Instance offers in preference order","placeholder":"region=us-east-1,type=t3.large,arch=x86_64|region=us-west-2,type=t3.large,arch=x86_64","default":"region=us-east-1,type=t3.medium,arch=x86_64"}),
                field(
                    "scheduler_role",
                    "IAM role EventBridge Scheduler assumes",
                    "arn:aws:iam::123456789012:role/crosstown-scheduler",
                ),
                json!({"key":"auth","label":"AWS access key","choices":["keychain","environment","profile"],"default":"keychain","member_only":true}),
                json!({"key":"profile","label":"Profile with static keys","default":"default","member_only":true,"when":{"key":"auth","value":"profile"}}),
                field("included_minutes", "Included minutes for this pool", "100"),
                field("max_job_minutes", "Maximum minutes per job", "10"),
                json!({"key":"minute_rate","label":"Included minutes per instance minute","placeholder":"1","member_only":true}),
                json!({"key":"minimum_minutes","label":"Minimum billable minutes per allocation","placeholder":"0","optional":true,"member_only":true}),
                json!({"key":"work_dir","label":"Dedicated directory on each instance","default":"/home/crosstown/work"}),
            ],
            "external" if self.driver.is_some() => vec![
                field("account", "Account label for your sandboxes", "team-builds"),
                json!({"key":"offer","format":"offers","label":"Sandbox sizes in preference order","placeholder":"size=large|size=default","default":"size=default"}),
                json!({"key":"auth","label":"API key","choices":["keychain","environment"],"default":"keychain","member_only":true}),
                json!({"key":"token_env","label":"API key variable name","default":"BOAT_TOKEN"}),
                field("included_minutes", "Included minutes for this pool", "100"),
                field("max_job_minutes", "Maximum minutes per job", "10"),
                rate,
                json!({"key":"minimum_minutes","label":"Minimum billable minutes per allocation","placeholder":"0","optional":true,"member_only":true}),
                json!({"key":"work_dir","label":"Dedicated directory on each sandbox","default":"/tmp/crosstown"}),
            ],
            "local" => vec![
                json!({"key":"hours","label":"Accept work during UTC hours (optional)","placeholder":"19:00-08:00","optional":true,"member_only":true}),
                json!({"key":"idle_for","label":"Wait for idle time (optional)","placeholder":"10m","optional":true,"member_only":true}),
                json!({"key":"power","label":"Power source","choices":["any","mains-only"],"default":"any","member_only":true}),
            ],
            "ssh" => vec![
                json!({"key":"host","label":"SSH alias or user@host","placeholder":"builder@host","discover":{"label":lookup,"source":source,"methods":[],"fills":["host"],"inspect":"platform"}}),
                field("work_dir", "Dedicated directory on host", "/srv/crosstown"),
                platform,
            ],
            "github" => vec![
                json!({"key":"auth","label":"GitHub credentials","choices":["environment","github-cli","keychain","github-app"],"default":"environment"}),
                json!({"key":"client_id","label":"Project GitHub App client ID","placeholder":"Iv1.example","member_only":true,"when":{"key":"auth","value":"github-app"}}),
                json!({"key":"installation_id","label":"Installation ID (optional)","placeholder":"Pin one installation","member_only":true,"optional":true,"when":{"key":"auth","value":"github-app"}}),
                json!({"key":"repo","label":"Private repository","placeholder":"owner/xt-runs",
                    "discover":{"label":"Find private repositories","source":"api.github.com","methods":["environment","github-cli"],"fills":["repo","branch"]}}),
                json!({"key":"branch","label":"Workflow branch","default":"main"}),
                runner,
                allowance,
                rate,
            ],
            "circleci" => vec![
                json!({"key":"auth","label":"CircleCI credentials","choices":["environment","keychain"],"default":"environment"}),
                repo,
                field("project", "CircleCI project slug", "circleci/org/project"),
                field("definition_id", "Pipeline definition ID", "Definition ID"),
                allowance,
                rate,
            ],
            "container" => vec![
                local_path("client", "Trusted Docker executable", "/usr/bin/docker"),
                local_path("socket", "Local Docker socket", "/var/run/docker.sock"),
                field("image", "Local image ID", "sha256:…"),
            ],
            "external" | "executor" => {
                let mut fields = vec![
                    local_path("adapter", "Trusted adapter executable", "/opt/bin/xt-adapter"),
                    field("account", "Account identifier", "team-builds"),
                    json!({"key":"offer","format":"offers","label":"Provider offers (optional)","placeholder":"size=large,region=west","optional":true}),
                    field("token_env", "Adapter token variable name", "STUDIO_TOKEN"),
                    field("included_minutes", "Included minutes for this pool", "100"),
                    field("max_job_minutes", "Maximum minutes per job", "10"),
                    rate,
                    json!({"key":"minimum_minutes","label":"Minimum billable minutes per allocation","placeholder":"0","optional":true,"member_only":true}),
                ];
                if self.kind == "external" {
                    fields.extend([
                        field("user", "SSH user", "builder"),
                        field("work_dir", "Dedicated directory on worker", "/srv/crosstown"),
                        platform,
                    ]);
                    fields.extend(super::adapter::machine_fields());
                } else {
                    fields.push(
                        json!({"key":"runtime","label":"Execution environment","choices":["host","container","vm"]}),
                    );
                }
                fields.push(json!({"key":"auth","label":"Sign-in method","choices":["keychain","oauth"],"default":"keychain","member_only":true}));
                for (key, label, placeholder) in [
                    ("client_id", "Public OAuth client ID", "Public client only"),
                    ("authorize_url", "Authorization URL", "https://accounts.example.org/authorize"),
                    ("token_url", "Token exchange URL", "https://accounts.example.org/token"),
                    ("scopes", "Permissions, separated by spaces", "jobs:read jobs:run"),
                    ("port", "Callback port on 127.0.0.1", "0 for a dynamic port"),
                ] {
                    let mut f = field(key, label, placeholder);
                    f["member_only"] = true.into();
                    f["when"] = json!({"key":"auth","value":"oauth"});
                    if key == "port" {
                        f["default"] = "28711".into();
                    }
                    if key == "scopes" {
                        f["optional"] = true.into();
                    }
                    fields.push(f);
                }
                fields
            }
            _ => unreachable!("unknown bundled connector"),
        };
        if let Some(cloud) = self.cloud {
            let host = fields.iter_mut().find(|f| f["key"] == "host").expect("cloud inventory requires SSH");
            host["discover"]["provider"] = cloud.description();
        }
        fields.push(json!({"key":"slots","label":"Concurrent slots","default":"1","minimum":1,"maximum":65536}));
        fields.push(json!({"key":"placement","label":"Placement","choices":["explicit","automatic"],"default":"explicit","member_only":true}));
        fields.push(json!({"key":"tags","label":"Target tags (optional, comma-separated)","placeholder":"render, sdk=16.10","optional":true}));
        // Only expose provider settings when this setup owns a new pool.
        if !matches!(self.kind.as_str(), "local" | "ssh") {
            fields.push(json!({"key":"provider_tags","label":"Provider tags (optional, comma-separated)","placeholder":"region=west, private-network","optional":true}));
        }
        fields
    }

    fn description(&self) -> Json {
        let mut value = json!(self);
        let (route, note) = match self.kind.as_str() {
            "external" if self.driver == Some(Name::Aws) => (
                "Built-in API",
                "Crosstown launches each instance through EC2's API with your access key, gives it a login key and a host key for that job, schedules its termination at the job's expiry and terminates it afterwards. Only allocate confirmed included minutes once per account.",
            ),
            "external" if self.driver.is_some() => (
                "Built-in API",
                "Crosstown creates each sandbox through the provider's API with your key, registers a login key for that job, pins the host key the provider reports and deletes the sandbox afterwards. Only allocate confirmed included minutes once per account.",
            ),
            "local" => {
                ("Local", "Runs on this computer. Use a single local target to avoid counting the same capacity twice.")
            }
            "ssh" => (
                "SSH",
                "Uses your SSH login and a native xtd helper. The host must already exist. Crosstown won’t provision it or manage the cloud account.",
            ),
            "github" => (
                "GitHub Actions",
                "Use a private runs repository or choose github-app for a single private project. Both require the Crosstown workflow and an enabled runner.",
            ),
            "circleci" => (
                "CircleCI",
                "Requires a project and pipeline, CIRCLECI_TOKEN or a keychain import, and separate access to push to the private runs repository.",
            ),
            "executor" => (
                "Job protocol",
                "Use an installed Crosstown job adapter. Choose keychain import or browser sign-in with a registered public OAuth client. Use one pool per account and only confirmed included minutes.",
            ),
            "external" => (
                "Machine protocol",
                "Use an installed Crosstown machine adapter, trusted SSH keys and a matching xtd. Choose keychain import or browser sign-in with a registered public OAuth client. Only allocate confirmed included minutes once per account.",
            ),
            "container" => (
                "Docker",
                "Use a trusted Docker executable and a local Linux image. No image is pulled. Guest networking stays off.",
            ),
            _ => unreachable!(),
        };
        value["route"] = route.into();
        value["note"] = if matches!(self.kind.as_str(), "github" | "circleci") {
            format!(
                "{note} Only included minutes can be used. Zero blocks dispatch. Never count the same allowance twice."
            )
            .into()
        } else {
            note.into()
        };
        value["fields"] = self.fields().into();
        // The workspace opens the machine finder from this card.
        if self.kind == "ssh" && self.cloud.is_none() && matches!(self.inventory, Inventory::Tailnet) {
            value["finder"] = "tailnet".into();
        }
        value
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Setup {
    pub(super) service: String,
    pub(super) name: String,
    #[serde(default)]
    pub(super) fields: BTreeMap<String, String>,
}

pub(super) const GITHUB_CLI: &str = "gh auth token --hostname github.com";
pub(super) fn repository(s: &str) -> bool {
    s.len() <= 512 && s.split('/').count() == 2 && s.split('/').all(segment)
}
pub(super) fn branch(s: &str) -> bool {
    s.len() <= 200
        && !s.contains("..")
        && s.split('/').all(|part| segment(part) && !part.ends_with('.') && !part.ends_with(".lock"))
}

pub(super) fn segment(s: &str) -> bool {
    !s.is_empty() && !s.starts_with(['-', '.']) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// A connection can describe multiple versions of one capability. Keep
// selectors, connector guarantees and the selected runner's facts separate.
fn connection_tags(value: Option<&String>, preset: &[String]) -> Result<Vec<String>> {
    let mut tags = Vec::new();
    let Some(value) = value else { return Ok(tags) };
    for label in value.split(',').map(str::trim) {
        let name = label.split([':', '=']).next().unwrap_or_default();
        ensure!(
            label.split_once('=').map_or_else(
                || label.split(':').all(segment),
                |(key, value)| segment(key) && config::valid_name(value)
            ) && !tags.iter().any(|t| t == label),
            Hint("Use distinct tags like render, sim:ios or sdk=16.10. Put comparisons on the run.")
        );
        ensure!(
            !RESERVED.contains(&name) && !preset.iter().any(|t| t.split([':', '=']).next() == Some(name)),
            Hint("Leave platform, connector, resource and runner preset fields out of custom tags.")
        );
        tags.push(label.to_owned());
    }
    Ok(tags)
}

/// Facts Crosstown reports itself. A custom tag must never claim them.
const RESERVED: &[&str] =
    &["kind", "os", "arch", "cap", "trust", "runtime", "tool", "cpu", "mem", "disk", "project-tools"];

/// Whether one label can be a custom target tag, as `connection_tags` checks.
pub(super) fn custom_tag(label: &str) -> bool {
    label.trim() == label && !label.contains(',') && connection_tags(Some(&label.to_owned()), &[]).is_ok()
}

pub(super) const OFFER_CHECK: &str =
    "Crosstown tries the next offer only after a capacity refusal. Verify matching capabilities and rates.";

// A small, reversible format for public adapter options. Structured or
// free-form parameters stay in advanced configuration.
fn put_offers(body: &mut Table, raw: &str) -> Result<()> {
    let mut offers = Vec::new();
    for choice in raw.split('|') {
        let mut offer = BTreeMap::new();
        for pair in choice.split(',') {
            let (key, value) = pair.trim().split_once('=').context(Hint("Enter key=value pairs for each offer."))?;
            ensure!(
                segment(value) && !value.contains("..") && value.len() <= 253,
                Hint("Use short public offer values with letters, digits, dots, dashes or underscores.")
            );
            ensure!(offer.insert(key.to_owned(), value.to_owned()).is_none(), Hint("Use each key once per offer."));
        }
        offers.push(offer);
    }
    let (primary, alternatives) = offers.split_first().context("missing offer")?;
    crate::external::validate_offer_list(primary, alternatives)
        .map_err(|_| Hint("Use distinct offers with the same keys. Start keys with a letter or digit."))?;
    body.insert("offer".into(), Value::try_from(primary)?);
    if !alternatives.is_empty() {
        body.insert("fallback_offers".into(), Value::try_from(alternatives)?);
    }
    Ok(())
}

pub(super) fn display_offers(target: &config::Target) -> Vec<String> {
    std::iter::once(&target.offer)
        .chain(&target.fallback_offers)
        .map(|o| o.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(","))
        .collect()
}

impl Setup {
    pub(super) fn change(&self) -> Result<Change> {
        self.build(false)?.context("incomplete setup")
    }

    // A proposal deliberately omits local executable and socket paths.
    // Only a member can supply those fields and produce a writable change.
    fn build(&self, request: bool) -> Result<Option<Change>> {
        let service =
            catalog().iter().find(|s| s.id == self.service).context(Hint("Choose a service in the library."))?;
        ensure!(literal(&self.name) && self.name.len() <= 64, Hint("Choose a short, unique target name."));
        let fields = service.fields();
        let mut values = self.fields.clone();
        let mut expected = 0;
        for field in &fields {
            let key = field["key"].as_str().unwrap();
            if request && field["member_only"] == true {
                ensure!(!values.contains_key(key), Hint("Leave member-only fields for the dashboard."));
                continue;
            }
            if let Some(condition) = field.get("when")
                && values.get(condition["key"].as_str().unwrap()).map(String::as_str) != condition["value"].as_str()
            {
                ensure!(!values.contains_key(key), Hint("Only supply fields for the selected connection settings."));
                continue;
            }
            if field["optional"] == true && !values.contains_key(key) {
                continue;
            }
            if request
                && (field["discover"].is_object() || field["detected_by"].is_string())
                && !values.contains_key(key)
            {
                continue;
            }
            expected += 1;
            if let Some(default) = field["default"].as_str() {
                values.entry(key.into()).or_insert_with(|| default.into());
            }
            let value = values.get(key).context(Hint("Complete all required connection fields."))?;
            ensure!(
                !value.is_empty()
                    && value.len() <= 512
                    && value.trim() == value
                    && !value.chars().any(char::is_control),
                Hint("Check field lengths and remove surrounding spaces.")
            );
            if field["local_path"] == true {
                ensure!(
                    value.starts_with('/') && value.len() > 1 && !value.split('/').any(|s| matches!(s, "." | "..")),
                    Hint("Choose an absolute local path.")
                );
            }
            if let Some(choices) = field["choices"].as_array() {
                ensure!(choices.iter().any(|c| c == value), Hint("Choose one of the available options."));
            }
        }
        ensure!(values.len() == expected, Hint("Only the listed connection fields are allowed."));
        let slots = values["slots"]
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=65536).contains(n) && n.to_string() == values["slots"])
            .context(Hint("Choose a whole number of slots from 1 to 65536."))?;
        let preset = service.runner_tags(values.get("runs_on").map(String::as_str));
        let tags = connection_tags(values.get("tags"), preset)?;
        let provider_tags = connection_tags(values.get("provider_tags"), preset)?;
        let mut provider = None;
        let mut body = Table::from_iter([("kind".into(), Value::from(service.kind.clone()))]);
        match service.kind.as_str() {
            "ssh" => {
                if request && !values.contains_key("host") {
                    super::check_work_dir(&values["work_dir"])?;
                    return Ok(None);
                }
                body = ssh(&values["host"], &values["work_dir"])?;
                if request && !values.contains_key("platform") {
                    return Ok(None);
                }
                let (os, arch) = values["platform"].split_once('-').unwrap();
                body.insert("os".into(), os.into());
                body.insert("arch".into(), arch.into());
            }
            "local" => {
                body = super::local_body(
                    values.get("hours").cloned(),
                    values.get("idle_for").cloned(),
                    values.get("power").is_some_and(|p| p == "mains-only"),
                )?;
            }
            "github" | "circleci" => {
                if let Some(repo) = values.get("repo") {
                    ensure!(repository(repo), Hint("Enter the runs repository as owner/name."));
                    body.insert("repo".into(), repo.clone().into());
                }
                // Never inherit another target's credentials or draw down an
                // existing CI allowance just because the transport matches.
                let included = if request {
                    0
                } else {
                    values["included_minutes"].parse::<u32>().context(Hint("Enter non-negative whole minutes."))?
                };
                body.insert("included_minutes".into(), i64::from(included).into());
                if let Some(s) = values.get("minute_rate") {
                    let rate = super::adapter::rate(s)?;
                    body.insert("minute_rate".into(), rate.into());
                }
                body.insert("provider".into(), format!("ci-{}", self.name).into());
                let mut pool = Table::from_iter([("included_only".into(), true.into())]);
                if service.kind == "github" {
                    ensure!(branch(&values["branch"]), Hint("Check the workflow branch name."));
                    body.insert("branch".into(), values["branch"].clone().into());
                    let label = &values["runs_on"];
                    ensure!(
                        service.runner_label(label),
                        Hint("Enter one runner label using letters, numbers, dots, dashes or underscores.")
                    );
                    body.insert("runs_on".into(), label.clone().into());
                    if let Some(profile) = service.profiles.iter().find(|p| p.label == base(label)) {
                        if let Some(arch) = &profile.arch {
                            body.insert("arch".into(), arch.clone().into());
                        }
                        body.insert("os".into(), profile.os.clone().into());
                        if let Some(rate) = service.default_rate(label) {
                            body.entry("minute_rate").or_insert(rate.into());
                        }
                    }
                    match values["auth"].as_str() {
                        "github-app" => {
                            if request {
                                return Ok(None);
                            }
                            let mut app = Table::from_iter([("client_id".into(), values["client_id"].clone().into())]);
                            if let Some(pin) = values.get("installation_id") {
                                let id = pin
                                    .parse::<i64>()
                                    .ok()
                                    .filter(|v| *v > 0)
                                    .context(Hint("Enter a positive installation ID."))?;
                                app.insert("installation_id".into(), id.into());
                            }
                            let app = Value::Table(app);
                            let parsed: crate::kind::github_app::App = app.clone().try_into()?;
                            parsed
                                .validate()
                                .map_err(|_| Hint("Check your GitHub App client ID and installation ID."))?;
                            pool.insert("github_app".into(), app);
                        }
                        "github-cli" => {
                            body.insert("token_command".into(), GITHUB_CLI.into());
                        }
                        "keychain" => {
                            body.insert("provider".into(), format!("{}-login", self.name).into());
                            pool.insert("login".into(), Value::Table(Table::new()));
                        }
                        _ => {}
                    }
                } else {
                    if values["auth"] == "keychain" {
                        pool.insert("login".into(), Value::Table(Table::new()));
                    }
                    let project = &values["project"];
                    ensure!(
                        project.split('/').count() == 3
                            && project.split('/').all(segment)
                            && segment(&values["definition_id"]),
                        Hint("Check the project slug and pipeline definition ID.")
                    );
                    for k in ["project", "definition_id"] {
                        body.insert(k.into(), values[k].clone().into());
                    }
                }
                provider = Some(pool);
            }
            "external" if service.driver == Some(Name::Aws) => {
                put_offers(&mut body, &values["offer"])?;
                let account = &values["account"];
                ensure!(
                    segment(account)
                        && !account.contains("..")
                        && account.len() <= 64
                        && account.as_bytes()[0].is_ascii_alphanumeric(),
                    Hint("Use a short account identifier.")
                );
                let offers: Vec<_> = std::iter::once(&body["offer"])
                    .chain(body.get("fallback_offers").and_then(Value::as_array).into_iter().flatten())
                    .map(|o| o.clone().try_into())
                    .collect::<Result<_, _>>()?;
                let offers: Vec<&BTreeMap<String, String>> = offers.iter().collect();
                let role = &values["scheduler_role"];
                ensure!(
                    crate::external::driver::aws_setup(&offers, role, values.get("profile").map(String::as_str)),
                    Hint(
                        "List offers as region=us-east-1,type=t3.large,arch=x86_64 and give the Scheduler role's ARN."
                    )
                );
                super::adapter::limits(&values, &mut body, request)?;
                super::check_work_dir(&values["work_dir"])?;
                body.insert("os".into(), "linux".into());
                body.insert("work_dir".into(), values["work_dir"].clone().into());
                if request {
                    return Ok(None);
                }
                let env = crate::external::driver::AWS_ENV.iter().map(|v| Value::from(*v)).collect();
                let mut machine = Table::from_iter([
                    ("driver".into(), Value::try_from(Name::Aws)?),
                    ("account".into(), account.clone().into()),
                    ("env".into(), Value::Array(env)),
                    ("pinned_ssh".into(), true.into()),
                    ("scheduler_role".into(), role.clone().into()),
                ]);
                if let Some(profile) = values.get("profile") {
                    machine.insert("profile".into(), profile.clone().into());
                }
                let mut pool = Table::from_iter([("machine".into(), Value::Table(machine))]);
                if values["auth"] == "keychain" {
                    let token = crate::external::driver::AWS_LOGIN_ENV;
                    let login = Table::from_iter([("token_env".into(), token.into())]);
                    pool.insert("login".into(), Value::Table(login));
                }
                provider = Some(pool);
                body.insert("provider".into(), format!("{}-{}", Name::Aws.title(), self.name).into());
            }
            "external" if service.driver.is_some() => {
                let raw = &values["offer"];
                let rate = boat_rate(raw)
                    .context(Hint("Choose sizes small, default, large or xlarge, like size=large|size=default."))?;
                put_offers(&mut body, raw)?;
                let account = &values["account"];
                let token = &values["token_env"];
                ensure!(
                    segment(account)
                        && !account.contains("..")
                        && account.len() <= 253
                        && account.as_bytes()[0].is_ascii_alphanumeric(),
                    Hint("Use a short account identifier.")
                );
                ensure!(
                    crate::secrets::valid(token) && !matches!(token.as_str(), "PWD" | "TMPDIR"),
                    Hint("Use the name of the API key variable.")
                );
                // The largest size sets the rate unless a member enters one.
                let mut limits = values.clone();
                limits.entry("minute_rate".into()).or_insert_with(|| rate.to_string());
                super::adapter::limits(&limits, &mut body, request)?;
                super::check_work_dir(&values["work_dir"])?;
                body.insert("os".into(), "linux".into());
                body.insert("work_dir".into(), values["work_dir"].clone().into());
                if request {
                    return Ok(None);
                }
                let driver = service.driver.context("missing driver")?;
                let machine = Table::from_iter([
                    ("driver".into(), Value::try_from(driver)?),
                    ("account".into(), account.clone().into()),
                    ("env".into(), Value::Array(vec![token.clone().into()])),
                    ("pinned_ssh".into(), true.into()),
                ]);
                let mut pool = Table::from_iter([("machine".into(), Value::Table(machine))]);
                if values["auth"] == "keychain" {
                    let login = Table::from_iter([("token_env".into(), token.clone().into())]);
                    pool.insert("login".into(), Value::Table(login));
                }
                provider = Some(pool);
                body.insert("provider".into(), format!("{}-{}", driver.title(), self.name).into());
            }
            "executor" | "external" => {
                if let Some(raw) = values.get("offer") {
                    put_offers(&mut body, raw)?;
                }
                let account = &values["account"];
                let token = &values["token_env"];
                ensure!(
                    segment(account)
                        && !account.contains("..")
                        && account.len() <= 253
                        && account.as_bytes()[0].is_ascii_alphanumeric(),
                    Hint("Use a short account identifier.")
                );
                ensure!(
                    crate::secrets::valid(token) && !matches!(token.as_str(), "PWD" | "TMPDIR"),
                    Hint("Use the name of the adapter credential variable.")
                );
                super::adapter::limits(&values, &mut body, request)?;
                let mut adapter = Table::new();
                let section = if service.kind == "external" {
                    let user = &values["user"];
                    ensure!(
                        segment(user) && !user.contains("..") && user.as_bytes()[0].is_ascii_alphanumeric(),
                        Hint("Enter a literal SSH user.")
                    );
                    super::check_work_dir(&values["work_dir"])?;
                    let (os, arch) = values["platform"].split_once('-').unwrap();
                    body.insert("os".into(), os.into());
                    body.insert("arch".into(), arch.into());
                    for k in ["work_dir", "user"] {
                        body.insert(k.into(), values[k].clone().into());
                    }
                    if !request {
                        super::adapter::machine(&values, &mut body, &mut adapter)?;
                    }
                    "machine"
                } else {
                    adapter.insert("runtime".into(), values["runtime"].clone().into());
                    "executor"
                };
                if request {
                    return Ok(None);
                }
                adapter.insert("protocol".into(), Value::Array(vec![values["adapter"].clone().into()]));
                adapter.insert("account".into(), account.clone().into());
                adapter.insert("env".into(), Value::Array(vec![token.clone().into()]));
                let mut login = Table::from_iter([("token_env".into(), token.clone().into())]);
                if values["auth"] == "oauth" {
                    let port =
                        values["port"].parse::<u16>().context(Hint("Choose a callback port from 0 to 65535."))?;
                    let oauth = crate::login::flow::OAuth {
                        port: Some(port),
                        client_id: values["client_id"].clone(),
                        authorize_url: values["authorize_url"].clone(),
                        token_url: values["token_url"].clone(),
                        scopes: values
                            .get("scopes")
                            .into_iter()
                            .flat_map(|v| v.split_ascii_whitespace())
                            .map(str::to_owned)
                            .collect(),
                    };
                    oauth.validate().map_err(|_| Hint("Check the public client ID, permissions and both sign-in URLs. Use HTTPS without credentials, queries or fragments."))?;
                    login.insert("oauth".into(), Value::try_from(oauth)?);
                }
                provider = Some(Table::from_iter([
                    (section.into(), Value::Table(adapter)),
                    ("login".into(), Value::Table(login)),
                ]));
                body.insert("provider".into(), format!("adapter-{}", self.name).into());
            }
            "container" => {
                let id = values["image"].strip_prefix("sha256:").unwrap_or_default();
                ensure!(
                    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                    Hint("Use the full sha256 image ID.")
                );
                if request {
                    return Ok(None);
                }
                body.insert("provider".into(), format!("{}-engine", self.name).into());
                body.insert("runtime".into(), "container".into());
                body.insert("image".into(), values["image"].clone().into());
                body.insert("egress".into(), Value::Array(vec![]));
                let engine =
                    Table::from_iter(["client", "socket"].map(|k| (k.to_owned(), Value::from(values[k].clone()))));
                provider = Some(Table::from_iter([("container".into(), Value::Table(engine))]));
            }
            _ => unreachable!(),
        }
        if !preset.is_empty() || !tags.is_empty() {
            body.insert("tags".into(), Value::Array(preset.iter().chain(&tags).cloned().map(Value::from).collect()));
        }
        if !provider_tags.is_empty() {
            provider.as_mut().context("missing provider")?.insert("tags".into(), Value::try_from(provider_tags)?);
        }
        body.insert("catalog".into(), self.service.clone().into());
        body.insert("slots".into(), i64::from(slots).into());
        body.insert("auto".into(), (values.get("placement").is_some_and(|v| v == "automatic")).into());
        Change::single(self.name.clone(), body, provider).map(Some)
    }
}

#[derive(Args)]
pub struct List {
    /// Filter by service, category or connection method
    #[arg(long)]
    pub search: Option<String>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct Connect {
    /// Service ID from xt connections
    service: String,
    /// Unique target name (defaults to the service ID)
    #[arg(long)]
    name: Option<String>,
    /// Non-secret connection field, repeat for each KEY=VALUE
    #[arg(long = "set", value_name = "KEY=VALUE")]
    fields: Vec<String>,
    /// Validate without saving
    #[arg(long, conflicts_with = "request")]
    dry_run: bool,
    /// Leave a proposal for a member to review in Connections
    #[arg(long)]
    pub request: bool,
    #[arg(long)]
    json: bool,
}

pub fn library() -> Result<Json> {
    Ok(json!({"version":1,"services":catalog().iter().map(Service::description).collect::<Vec<_>>()}))
}

pub fn list(args: List) -> Result<i32> {
    let state = State::open()?;
    let grant = agent::current(&state)?;
    let mut data = library()?;
    let services = data["services"].as_array_mut().unwrap();
    if let Some(search) = &args.search {
        let q = search.to_lowercase();
        services.retain(|s| {
            ["title", "category", "route", "id"]
                .iter()
                .any(|k| s[k].as_str().unwrap_or_default().to_lowercase().contains(&q))
        });
    }
    let path = config::config_path();
    let raw = if path.try_exists()? { fs::read_to_string(&path)? } else { String::new() };
    let mut cfg = config::Config::parse_for_console(&raw, true)?;
    cfg.path = path;
    let table = toml::from_str(&raw)?;
    let rows = crate::ops::target_report(&cfg, &state, &[])?;
    for service in services.iter_mut() {
        service["configured"] =
            json!(rows.iter().filter(|r| r["catalog"] == service["id"]).map(|r| &r["name"]).collect::<Vec<_>>());
    }
    let mut targets = vec![];
    for r in &rows {
        if args.search.is_some() && !services.iter().any(|s| s["id"] == r["catalog"]) {
            continue;
        }
        let name = r["name"].as_str().context("target missing")?;
        let check = super::health::Destination::new(&cfg, &table, &state, name)?.last();
        let mut row = json!({"name":name,"kind":r["kind"],"catalog":r["catalog"],"last_check":check,"slots":r["slots"],"auto":r["auto"],
            "target_tags":r["target_tags"],"provider_tags":r["provider_tags"]});
        if r["catalog"].is_string()
            && let Some(summary) = super::manage::reuse_summary(&cfg, &table, name, grant.is_none())
        {
            row["reuse"] = summary;
        }
        if let Some(overflow) = crate::shims::policy::summary(&cfg, name) {
            row["overflow"] = overflow;
        }
        targets.push(row);
    }
    data["targets"] = json!(targets);
    if args.json {
        println!("{data}");
    } else {
        for s in data["services"].as_array().unwrap() {
            let names = |k: &str| s[k].as_str().unwrap_or_default();
            let keys = s["fields"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["key"].as_str().unwrap())
                .collect::<Vec<_>>()
                .join(", ");
            let n = s["configured"].as_array().unwrap().len();
            println!(
                "{:<18} {:<22} {:<15} {keys}{}",
                names("id"),
                names("title"),
                names("route"),
                if n == 0 { String::new() } else { format!(" · {n} configured") }
            );
        }
        for t in targets {
            println!(
                "{} · {} {} · {}",
                t["name"].as_str().unwrap(),
                t["slots"],
                if t["slots"] == 1 { "slot" } else { "slots" },
                if t["auto"] == true { "Automatic placement" } else { "Explicit selection" }
            );
            if let Some(reuse) = t.get("reuse") {
                let name = t["name"].as_str().unwrap_or_default();
                println!(
                    "{name} · Reuse provider with xt reuse-connection {name} NEW{}",
                    if grant.is_some() { " --request" } else { "" }
                );
                if let Some(peers) = reuse["shared_with"].as_array().filter(|p| !p.is_empty()) {
                    println!(
                        "{name} · Shared with {}",
                        peers.iter().filter_map(Json::as_str).collect::<Vec<_>>().join(", ")
                    );
                }
            }
            for (field, source) in [("target_tags", "Target"), ("provider_tags", "Provider")] {
                if let Some(tags) = t[field].as_array().filter(|tags| !tags.is_empty()) {
                    println!(
                        "{} · {source} tags · {}",
                        t["name"].as_str().unwrap(),
                        tags.iter().filter_map(Json::as_str).collect::<Vec<_>>().join(" ")
                    );
                }
            }
            if let (Some(name), Some(at)) = (t["name"].as_str(), t["last_check"]["checked_at"].as_u64()) {
                let outcome = if t["last_check"]["passed"] == true { "Passed" } else { "Failed" };
                println!("{name} · {outcome} · {}s ago", time::now_s().saturating_sub(at));
                super::health::print_capacity(&t["last_check"]);
            }
        }
        if grant.is_some() {
            println!(
                "Use xt connect SERVICE --request to propose a connection. Omit member-only fields shown in --json."
            );
        }
    }
    Ok(0)
}

#[derive(Serialize, Deserialize)]
struct Proposal {
    setup: Setup,
    expires: u64,
    config: std::path::PathBuf,
}

pub fn proposals(state: &State, cfg: &config::Config) -> Result<Vec<Json>> {
    let auth = Authority::open(state)?;
    let mut owners = vec![("member".to_owned(), "Local client".to_owned())];
    owners.extend(auth.active_grants().map(|g| (g.key.clone(), g.name.clone())));
    let mut result = vec![];
    for (key, label) in owners {
        let path = state.root.join(format!("connection-{key}.json"));
        let Ok(bytes) = fs::read(path) else { continue };
        let Ok(p) = serde_json::from_slice::<Proposal>(&bytes) else { continue };
        if p.expires <= time::now_s()
            || p.config != std::path::absolute(&cfg.path)?
            || cfg.targets.contains_key(&p.setup.name)
            || p.setup.build(true).is_err()
        {
            continue;
        }
        result.push(json!({"setup":p.setup,"from":label,"expires":p.expires}));
    }
    Ok(result)
}

pub(super) fn parse_fields(items: Vec<String>) -> Result<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    for field in items {
        let (k, v) = field.split_once('=').context("pass connection fields as --set KEY=VALUE")?;
        ensure!(fields.insert(k.to_owned(), v.to_owned()).is_none(), "duplicate connection field");
    }
    Ok(fields)
}

pub fn connect(args: Connect) -> Result<i32> {
    let fields = parse_fields(args.fields)?;
    let setup = Setup { name: args.name.unwrap_or_else(|| args.service.clone()), service: args.service, fields };
    if args.request {
        setup.build(true)?;
        let state = State::open()?;
        let grant = agent::current(&state)?;
        let key = grant.as_ref().map_or("member", |g| g.key.as_str());
        let config = std::path::absolute(config::config_path())?;
        // Check collisions against the same visible names as the catalogue.
        // Never disclose hidden targets to a restricted agent.
        if config.try_exists()? {
            let cfg = config::Config::parse_for_console(&fs::read_to_string(&config)?, true)?;
            ensure!(
                !crate::ops::target_report(&cfg, &state, &[])?.iter().any(|row| row["name"] == setup.name),
                "target already configured, choose another name"
            );
        }
        let proposal = Proposal { setup, expires: time::now_s() + 3600, config };
        write_atomic(&state.root.join(format!("connection-{key}.json")), &serde_json::to_vec(&proposal)?)?;
        let receipt = json!({"version":1,"written":false,"status":"pending_review","target":proposal.setup.name,"service":proposal.setup.service,"expires":proposal.expires});
        if args.json {
            println!("{receipt}");
        } else {
            println!("Open xt ui --connections to review the request.");
        }
        return Ok(0);
    }
    ensure!(!agent::present(), "agent credentials may only request a connection");
    let opts = Options { slots: None, tags: vec![], auto: false, dry_run: args.dry_run, json: args.json };
    publish(setup.change()?, &opts, false)
}
