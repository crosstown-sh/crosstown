use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::{
    admission::{Resources, Slots},
    credential, duration,
};

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub agents: BTreeMap<String, crate::identity::agent::Template>,
    #[serde(default)]
    pub members: BTreeMap<String, crate::state::budget::Member>,
    #[serde(default)]
    pub teams: BTreeMap<String, crate::state::budget::Team>,
    #[serde(default)]
    pub intercept: Intercept,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub targets: BTreeMap<String, Target>,
    #[serde(default)]
    pub providers: BTreeMap<String, Provider>,
    #[serde(default)]
    pub(crate) artifact_stores: BTreeMap<String, crate::results::Store>,
    #[serde(default)]
    pub groups: BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    pub path: PathBuf,
    #[serde(skip)]
    source_digest: Option<ring::digest::Digest>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Intercept {
    pub tools: Vec<String>,
    pub save_output: bool,
    #[serde(rename = "move")]
    pub moving: bool,
    pub move_after: Option<String>,
    pub targets: Option<Vec<String>>,
    pub fetch: BTreeMap<String, Vec<String>>,
    pub needs: BTreeMap<crate::classify::Class, Vec<String>>,
}

/// Defaults and opt-in usage reconciliation for targets sharing a provider.
/// The connector supplies authentication, delivery and billing evidence.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub(crate) login: Option<crate::login::profile::Profile>,
    /// An operator restriction may tighten but never relax connector policy.
    #[serde(default)]
    pub included_only: bool,
    pub(crate) github_app: Option<crate::kind::github_app::App>,
    pub billing: Option<String>,
    #[serde(default)]
    pub reconcile_usage: bool,
    pub start_time: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub machine: Option<crate::external::Spec>,
    pub container: Option<crate::kind::container::Engine>,
    pub vm: Option<crate::kind::vm::Engine>,
    pub executor: Option<crate::external::executor::Spec>,
}

impl Intercept {
    pub fn delay_us(&self) -> Result<u64> {
        duration::parse(self.move_after.as_deref().unwrap_or("30s"))?
            .checked_mul(1_000_000)
            .context("intercept.move_after too large")
    }
    pub fn selectors(&self, class: crate::classify::Class) -> Vec<String> {
        let mut needs = self.needs.get(&class).cloned().unwrap_or_default();
        if let Some(label) = class.movement_tag()
            && !needs.iter().filter_map(|s| crate::tags::Selector::parse(s)).any(|selector| selector.name == label)
        {
            needs.push(label.into());
        }
        needs
    }

    /// A new detector must never silently expand the set of machines
    /// allowed to receive an intercepted command. An explicit tool
    /// requirement lets an operator opt in to measured capabilities.
    pub(crate) fn match_target(
        &self,
        class: crate::classify::Class,
        target: &Target,
    ) -> std::result::Result<Vec<crate::tags::Selector>, String> {
        let needs = self.selectors(class);
        let pending = target.connector().capabilities(target).match_needs(&needs, &target.all_tags())?;
        if let Some(label) = class.movement_tag()
            && let Some(missing) = pending.iter().find(|s| s.name == label)
            && !crate::software::measured(&needs, label)
        {
            return Err(missing.to_string());
        }
        Ok(pending)
    }
    pub(crate) fn eligible(t: &Target) -> bool {
        t.owned_worker() && !t.worker_guest() && t.secrets.is_empty() && t.is_own()
    }

    pub fn permits(&self, name: &str, t: &Target) -> bool {
        self.moving
            && Self::eligible(t)
            && self.targets.as_ref().map_or(t.auto, |names| names.iter().any(|n| n == name))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TreePolicy {
    Committed,
    Working,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    #[serde(default = "default_paid")]
    pub paid: String,
    #[serde(default = "yes")]
    pub supersede: bool,
}

impl Default for Defaults {
    fn default() -> Self {
        Defaults { paid: default_paid(), supersede: true }
    }
}

fn default_paid() -> String {
    "never".into()
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Local,
    Container,
    Vm,
    Ssh,
    Xtd,
    Github,
    Circleci,
    Oracle,
    External,
    Executor,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Local => "local",
            Kind::Container => "container",
            Kind::Vm => "vm",
            Kind::Ssh => "ssh",
            Kind::Xtd => "xtd",
            Kind::Github => "github",
            Kind::Circleci => "circleci",
            Kind::Oracle => "oracle",
            Kind::External => "external",
            Kind::Executor => "executor",
        }
    }

    /// The provider executes commands directly, without a Crosstown worker.
    pub fn is_executor(self) -> bool {
        matches!(self.backend(), crate::connector::Backend::Executor(_))
    }

    /// Each job has its own reservation, including ephemeral machines.
    pub fn metered(self) -> bool {
        self.is_executor() || self.connector().metered_machine()
    }

    /// The tree leaves your machines: a provider's runner, or a machine you rent. Such a
    /// target takes committed work unless --dirty says otherwise, and never a file that
    /// looks like a secret.
    pub fn is_offsite(self) -> bool {
        self.connector().profile().trust != "own"
    }
}

/// A size to start a rented machine at.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Shape {
    pub ocpus: f64,
    pub memory_gbs: f64,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub wake: Option<crate::wake::Wake>,
    pub start_time: Option<String>,
    #[serde(default)]
    pub results: Vec<String>,
    pub artifact_store: Option<String>,
    #[serde(default)]
    pub secrets: Vec<String>,
    /// An explicit list delegates resolution to the executor, even if empty.
    pub provider_secrets: Option<Vec<String>>,
    pub kind: Kind,
    /// Descriptive catalogue entry only. Never grants capabilities.
    pub catalog: Option<String>,
    /// Original catalogue target name used to generate a reused provider ID.
    /// Descriptive only. Dispatch and accounting use the explicit provider.
    pub catalog_origin: Option<String>,
    pub tree: Option<TreePolicy>,
    /// Minimum isolation the connector must already provide.
    pub runtime: Option<String>,
    /// None delegates to the provider. An explicit empty list denies all egress.
    pub egress: Option<Vec<String>>,
    #[serde(default)]
    pub browser: bool,
    #[serde(default)]
    pub worker_queue: bool,
    /// Use owner-approved, checksum-pinned toolchains on this host.
    #[serde(default)]
    pub toolchains: bool,
    pub worker_device: Option<String>,
    #[serde(skip)]
    pub peer_name: Option<String>,
    #[serde(default = "yes")]
    pub sessions: bool,
    pub slots: Option<Slots>,
    #[serde(default)]
    pub reserve: Resources,
    #[serde(default, deserialize_with = "crate::availability::idle_for")]
    pub idle_for: Option<u64>,
    pub hours: Option<crate::time::Hours>,
    pub on_battery: Option<bool>,
    pub agent_max_wait: Option<String>,
    pub max_running: Option<u32>,
    pub arch: Option<String>,
    pub os: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(skip)]
    pub provider_tags: Vec<String>,
    #[serde(skip)]
    pub(crate) provider_included_only: bool,
    #[serde(skip)]
    pub machine: Option<crate::external::Spec>,
    #[serde(skip)]
    pub job_provider: Option<crate::external::executor::Spec>,
    #[serde(skip)]
    pub container: Option<crate::kind::container::Engine>,
    #[serde(skip)]
    pub vm: Option<crate::kind::vm::Engine>,
    #[serde(default)]
    pub offer: BTreeMap<String, String>,
    #[serde(default)]
    pub fallback_offers: Vec<BTreeMap<String, String>>,
    pub cost: Option<String>,
    pub provider: Option<String>,
    pub included_minutes: Option<f64>,
    pub minute_rate: Option<f64>,
    /// Minimum elapsed minutes charged per started provider job, before rate multiplication.
    #[serde(default)]
    pub minimum_minutes: u32,
    pub price_per_minute: Option<String>,
    /// The longest its provider lets a job run, in minutes: 360 for github (GitHub's
    /// limit), 60 for circleci (the Free plan's; Performance 180, Scale 300).
    pub max_job_minutes: Option<u64>,
    pub cache: Option<String>,
    #[serde(default = "yes")]
    pub auto: bool,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub pass_env: Vec<String>,
    pub setup: Option<String>,
    #[serde(default)]
    pub overlay: BTreeMap<String, String>,

    // ssh
    pub host: Option<String>,
    /// Additional addresses of this same pinned xtd, in connection order.
    pub fallbacks: Option<Vec<String>>,
    pub port: Option<u16>,
    pub identity: Option<String>,
    pub work_dir: Option<String>,
    #[serde(default)]
    pub ssh_options: Vec<String>,
    /// The ssh program and any leading arguments, in place of `ssh`.
    pub ssh: Option<Vec<String>>,
    /// The only SSH host keys to accept for `host`, as `TYPE BASE64`. Crosstown
    /// copies them from the member's tailnet when a device publishes them.
    #[serde(default)]
    pub host_keys: Vec<String>,
    /// A local xtd executable built for this host, if different from the client.
    pub xtd_path: Option<String>,

    #[serde(skip)]
    pub(crate) login: Option<crate::login::profile::Binding>,
    // github
    #[serde(skip)]
    pub(crate) github_app: Option<crate::kind::github_app::App>,
    pub repo: Option<String>,
    pub runs_on: Option<toml::Value>,
    pub token_env: Option<String>,
    /// A command that prints the token, in place of token_env (e.g. `gh auth token`).
    pub token_command: Option<String>,
    pub api_url: Option<String>,
    pub push_url: Option<String>,
    /// The runs repository's branch that holds the workflow.
    pub branch: Option<String>,
    pub workflow: Option<String>,
    /// Billing identity for the connector. Report only unless the pool opts in.
    pub billing: Option<String>,
    /// Files whose content keys the cache (a lockfile).
    #[serde(default)]
    pub cache_key_files: Vec<String>,

    // circleci
    pub project: Option<String>,
    pub definition_id: Option<String>,
    /// "docker" (the default) or "machine".
    pub executor: Option<String>,
    pub image: Option<String>,
    /// Paired with the immutable image ID on an owned container target.
    pub image_manifest: Option<String>,
    pub resource_class: Option<String>,
    /// The variable holding a token that can push to the runs repository.
    pub push_token_env: Option<String>,
    /// A command that prints that token, in place of push_token_env.
    pub push_token_command: Option<String>,

    // oracle: an Oracle Cloud instance that exists, started for runs and stopped by
    // its own watchdog when its lease lapses. Running, it is an ssh target.
    /// The instance's OCID.
    pub instance: Option<String>,
    pub region: Option<String>,
    pub tenancy: Option<String>,
    /// The API user: it needs only to read, start, stop and resize the instance.
    pub user: Option<String>,
    /// The API key's fingerprint, as Oracle shows it.
    pub fingerprint: Option<String>,
    /// A command that prints the API key (PEM), in place of key_env.
    pub key_command: Option<String>,
    /// The variable holding the API key [default: OCI_API_KEY].
    pub key_env: Option<String>,
    /// Sizes to start it at, tried in order when Oracle has no room for one.
    #[serde(default)]
    pub shapes: Vec<Shape>,
    /// List prices: a core (OCPU) for an hour, and a GB of memory for an hour.
    pub core_hour: Option<f64>,
    pub gb_hour: Option<f64>,
    pub(crate) oracle_allowance: Option<crate::kind::oracle::allowance::Plan>,
    #[serde(skip)]
    pub oracle_pool: Option<String>,
    /// What it may cost in a month at those prices. A run that could take it past is
    /// refused, whatever --paid says.
    pub budget: Option<f64>,
    pub currency: Option<String>,
    /// The command on the machine that holds it for a run: `<lease> take|renew <run>
    /// <seconds>` and `<lease> release <run> <seconds>`.
    pub lease: Option<String>,
    /// How long a lease lasts unless renewed [default: 5m]. It is renewed every minute.
    pub lease_ttl: Option<String>,
    /// How long the machine stays up after a run, for the next [default: 10m].
    pub linger: Option<String>,
    /// The longest the machine stays up, whatever its lease says: its watchdog's own
    /// ceiling. A run isn't begun on a machine that would reach it first: xt restarts
    /// the machine for the run instead.
    pub uptime_max: Option<String>,
    /// Owned by a foreground pool supervisor. A target never starts idle
    /// machines merely because it was listed or selected by a job.
    #[serde(default)]
    pub warm: u32,
    pub warm_hours: Option<String>,
    /// Exact push URL for a private destination whose API xt cannot check.
    #[serde(default, deserialize_with = "private_destination")]
    pub assume_private: Option<String>,
    /// Exact HTTPS download hosts that may receive this provider token.
    #[serde(default)]
    pub credential_hosts: Vec<String>,
    /// The GitHub API a circleci target asks whether its runs repository is private.
    pub github_api_url: Option<String>,
    /// Where CircleCI serves a circleci target's artifacts. It needs the
    /// target's token [default: https://output.circle-artifacts.com].
    pub artifacts_url: Option<String>,
}

fn private_destination<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    match toml::Value::deserialize(d)? {
        toml::Value::String(url) if !url.is_empty() => Ok(Some(url)),
        toml::Value::Boolean(false) => Ok(None),
        _ => Err(serde::de::Error::custom("assume_private must name the exact push_url instead of true")),
    }
}

impl Target {
    /// How many runs it takes at once.
    pub fn capacity(&self) -> u32 {
        self.slots.as_ref().map(Slots::total).or(self.max_running).unwrap_or(if self.kind.is_executor() {
            4
        } else {
            1
        })
    }

    /// Your own machine: its minutes cost nothing.
    pub fn is_own(&self) -> bool {
        match self.cost.as_deref() {
            Some("own") => true,
            Some(_) => false,
            None => !self.kind.is_offsite(),
        }
    }

    /// Its build output stays between runs.
    pub fn is_persistent(&self) -> bool {
        self.connector().capabilities(self).has("persistent_cache")
            || matches!(self.cache.as_deref(), Some("sticky" | "persistent"))
    }

    /// Where an oracle target's API key comes from.
    pub fn key_source(&self) -> credential::Source<'_> {
        credential::Source {
            login: None,
            command: self.key_command.as_deref(),
            var: self.key_env.clone().unwrap_or_else(|| "OCI_API_KEY".into()),
        }
    }

    pub fn included_only(&self) -> bool {
        self.provider_included_only || self.connector().included_only()
    }

    /// What it may use in a month, in its pool's unit: included minutes, or money.
    pub fn allowance(&self) -> f64 {
        self.included_minutes.or(self.budget).unwrap_or(0.0)
    }

    /// A target whose allowance is a budget: never passed, paid or not.
    pub fn hard_cap(&self) -> bool {
        self.kind == Kind::Oracle
    }

    /// What a minute of it uses of its allowance: included minutes per runner minute,
    /// or for a rented machine the price of a minute at its largest size.
    pub fn rate(&self) -> f64 {
        match self.kind {
            Kind::Oracle => self.shapes.iter().map(|s| self.shape_price_minute(*s)).fold(0.0, f64::max),
            _ => self.minute_rate.unwrap_or(1.0),
        }
    }

    /// The list price of a minute at this size.
    pub fn shape_price_minute(&self, s: Shape) -> f64 {
        (s.ocpus * self.core_hour.unwrap_or(0.0) + s.memory_gbs * self.gb_hour.unwrap_or(0.0)) / 60.0
    }

    /// Where its API token comes from.
    pub fn token_source(&self) -> credential::Source<'_> {
        let default = if self.kind == Kind::Circleci { "CIRCLECI_TOKEN" } else { "GITHUB_TOKEN" };
        credential::Source {
            login: self.login.as_ref(),
            command: self.token_command.as_deref(),
            var: self.token_env.clone().unwrap_or_else(|| default.into()),
        }
    }

    /// Where the token that pushes snapshots to its runs repository comes from.
    pub fn push_token_source(&self) -> credential::Source<'_> {
        match self.kind {
            Kind::Circleci => credential::Source {
                login: None,
                command: self.push_token_command.as_deref(),
                var: self.push_token_env.clone().unwrap_or_else(|| "GITHUB_TOKEN".into()),
            },
            _ => self.token_source(),
        }
    }

    /// Every token a run on it needs.
    pub fn token_sources(&self) -> Vec<credential::Source<'_>> {
        match self.kind {
            Kind::Github if self.github_app.is_some() => Vec::new(),
            Kind::Github => vec![self.token_source()],
            Kind::Circleci => vec![self.token_source(), self.push_token_source()],
            Kind::Oracle => vec![self.key_source()],
            _ => Vec::new(),
        }
    }

    pub fn provider_name(&self, target: &str) -> String {
        if self.is_own() {
            return "own".into();
        }
        self.provider
            .clone()
            .unwrap_or_else(|| if self.kind.is_executor() { self.kind.name().into() } else { target.into() })
    }

    pub fn arch(&self) -> Option<String> {
        self.arch.clone().or_else(|| match self.kind {
            Kind::Local => Some(host_arch().into()),
            Kind::Vm => Some("x64".into()),
            _ if self.worker_vm() => Some("x64".into()),
            Kind::Container if self.image_manifest.is_some() => crate::kind::container::approved_arch(self),
            _ => None,
        })
    }

    pub fn os(&self) -> Option<String> {
        self.os.clone().or_else(|| match self.kind {
            _ if self.worker_guest() => Some("linux".into()),
            Kind::Local => Some(host_os().into()),
            Kind::Github | Kind::Circleci | Kind::Container | Kind::Vm => Some("linux".into()),
            Kind::Ssh | Kind::Xtd | Kind::Oracle | Kind::External | Kind::Executor => None,
        })
    }

    /// Explicit provider identity, or the connector's own default offering.
    /// This lookup never uses or changes the budget pool.
    pub fn provider_key(&self) -> &str {
        self.provider.as_deref().unwrap_or(self.kind.name())
    }

    /// The legacy browser switch is an explicit target declaration.
    pub fn target_tags(&self) -> Vec<String> {
        let mut tags = self.tags.clone();
        self.add_browser_tag(&mut tags);
        tags
    }

    fn add_browser_tag(&self, tags: &mut Vec<String>) {
        if self.browser && !tags.iter().any(|t| t == "browser") {
            tags.push("browser".into());
        }
    }

    /// Target and provider labels, with arch:, os: and kind: added.
    pub fn all_tags(&self) -> Vec<String> {
        let mut tags = self.provider_tags.clone();
        for tag in &self.tags {
            if !tags.contains(tag) {
                tags.push(tag.clone());
            }
        }
        if let Some(a) = self.arch() {
            tags.push(format!("arch:{a}"));
        }
        if let Some(o) = self.os() {
            tags.push(format!("os:{o}"));
        }
        self.add_browser_tag(&mut tags);
        tags.push(format!("kind:{}", self.kind.name()));
        tags
    }
}

pub fn host_arch() -> &'static str {
    worker_arch(std::env::consts::ARCH)
}

pub(crate) fn worker_arch(arch: &str) -> &str {
    match arch {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    }
}

pub fn host_os() -> &'static str {
    std::env::consts::OS
}

pub fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("XT_CONFIG") {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"));
    base.join("crosstown").join("targets.toml")
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Expand a leading ~/ to the home directory.
pub fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(path),
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = config_path();
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("no config at {} (set XT_CONFIG to use another file)", path.display()))?;
        let mut config = Self::parse(&text).with_context(|| format!("in {}", path.display()))?;
        config.path = path;
        config.source_digest = Some(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()));
        Ok(config)
    }

    /// Called under the queue lock, before publishing a ticket. A target
    /// may have been edited after this command loaded its configuration.
    pub(crate) fn check_connections(&self, eligible: &[String]) -> Result<()> {
        if let Some(original) = self.source_digest
            && eligible.iter().any(|n| self.targets.get(n).is_some_and(|t| t.catalog.is_some()))
        {
            let bytes = std::fs::read(&self.path)?;
            anyhow::ensure!(
                ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref() == original.as_ref(),
                "connection settings changed before admission, review the target and retry"
            );
        }
        Ok(())
    }

    pub fn parse(text: &str) -> Result<Config> {
        Self::parse_for_console(text, false)
    }

    pub fn parse_for_console(text: &str, allow_empty: bool) -> Result<Config> {
        let mut config: Config = toml::from_str(text)?;
        for (name, target) in &mut config.targets {
            if target.kind == Kind::Xtd {
                target.peer_name = Some(name.clone());
            }
            if let Some(provider) = config.providers.get(target.provider_key()) {
                target.provider_tags.clone_from(&provider.tags);
                target.provider_included_only = provider.included_only;
                if target.billing.is_none() {
                    target.billing.clone_from(&provider.billing);
                }
                if target.start_time.is_none() {
                    target.start_time.clone_from(&provider.start_time);
                }
                if target.kind == Kind::Github {
                    target.github_app.clone_from(&provider.github_app);
                } else if target.kind == Kind::Container {
                    target.container.clone_from(&provider.container);
                } else if target.kind == Kind::Vm {
                    target.vm.clone_from(&provider.vm);
                } else if target.kind == Kind::External {
                    target.machine.clone_from(&provider.machine);
                } else if target.kind == Kind::Executor {
                    target.job_provider.clone_from(&provider.executor);
                }
            }
        }
        crate::login::profile::bind(&mut config)?;
        config.validate(allow_empty)?;
        crate::kind::oracle::allowance::bind(&mut config)?;
        Ok(config)
    }

    fn validate(&self, allow_empty: bool) -> Result<()> {
        crate::state::budget::validate(self)?;
        crate::billing::validate(self)?;
        for (name, store) in &self.artifact_stores {
            store.validate(name).with_context(|| format!("artifact store {name}"))?;
        }
        for (name, p) in &self.providers {
            if let Some(engine) = &p.vm {
                engine.validate().with_context(|| format!("provider {name}: vm"))?;
            }
            if let Some(engine) = &p.container {
                engine.validate().with_context(|| format!("provider {name}: container"))?;
            }
            if let Some(app) = &p.github_app {
                app.validate().with_context(|| format!("provider {name}: github_app"))?;
            }
            if let Some(text) = &p.start_time {
                duration::parse(text).with_context(|| format!("provider {name}: start_time"))?;
            }
        }
        self.intercept.delay_us()?;
        if let Some(names) = &self.intercept.targets {
            for name in names {
                let target = self.target(name)?;
                if !target.owned_worker() || !target.is_own() {
                    bail!("intercept.targets: {name} is not an owned worker");
                }
            }
        }
        for (class, needs) in &self.intercept.needs {
            if *class == crate::classify::Class::Pass {
                bail!("intercept.needs: pass commands cannot move");
            }
            crate::software::Selection::new(needs, &[]).context("intercept.needs")?;
            for need in needs {
                if crate::admission::Resources::tag(need) || crate::tags::Selector::parse(need).is_none() {
                    bail!("intercept.needs: expected a capability, tool or tag, got {need:?}");
                }
            }
        }
        for (class, paths) in &self.intercept.fetch {
            if !matches!(class.as_str(), "test" | "check" | "browser" | "build") {
                bail!("intercept.fetch: invalid class {class}");
            }
            for path in paths {
                if !crate::overflow::valid_pattern(path) {
                    bail!("intercept.fetch: invalid relative output path {path:?}");
                }
            }
        }
        for tool in &self.intercept.tools {
            if !valid_name(tool) || tool.starts_with(['.', '-']) || matches!(tool.as_str(), "xt" | "xtd") {
                bail!("intercept.tools: expected a tool name, got {tool:?}");
            }
        }
        paid_after_secs(&self.defaults.paid).context("defaults.paid")?;
        if !allow_empty && self.targets.is_empty() {
            bail!("no targets");
        }
        let mut included_limits = BTreeMap::new();
        for (name, t) in &self.targets {
            if t.provider_included_only {
                anyhow::ensure!(
                    t.kind.metered() && !t.is_own() && !t.hard_cap() && t.budget.is_none(),
                    "target {name}: included_only requires a metered target using included minutes"
                );
                let pool = t.provider_name(name);
                let limit = included_limits.entry(pool.clone()).or_insert(t.allowance());
                anyhow::ensure!(
                    *limit == t.allowance(),
                    "provider {pool}: included_only requires the same included_minutes across all targets"
                );
            }
            if let Some(app) = &t.github_app {
                app.validate_target(t).with_context(|| format!("target {name}: github_app"))?;
            }
            crate::secrets::policy(t, &[], None, false).with_context(|| format!("target {name} secrets"))?;
            if let Some(store) = &t.artifact_store {
                anyhow::ensure!(
                    self.artifact_stores.contains_key(store),
                    "target {name}: unknown artifact_store {store}"
                );
                anyhow::ensure!(
                    t.shares_host_resources() || t.owned_worker(),
                    "target {name}: artifact_store requires local collection or an owned native worker"
                );
            }
            crate::results::validate_defaults(&t.results).with_context(|| format!("target {name} results"))?;
            if let Some(wake) = &t.wake {
                wake.validate(self, name, t).with_context(|| format!("target {name}: wake"))?;
            }
            if let Some(text) = &t.start_time {
                duration::parse(text).with_context(|| format!("target {name}: start_time"))?;
            }
            if t.minimum_minutes > 0 && (!t.kind.metered() || t.is_own()) {
                bail!("target {name}: minimum_minutes requires a metered provider");
            }
            if t.kind.metered()
                && (!t.rate().is_finite()
                    || t.rate() <= 0.0
                    || t.included_minutes.is_some_and(|n| !n.is_finite() || n < 0.0))
            {
                bail!("target {name}: invalid provider rate or allowance");
            }
            if let Some(price) = &t.price_per_minute
                && (!t.kind.metered() || crate::identity::agent::usd(price)? == 0)
            {
                bail!("target {name}: price_per_minute needs a positive USD price for a metered provider");
            }
            crate::external::pool::validate(t).with_context(|| format!("target {name}"))?;
            if t.toolchains {
                anyhow::ensure!(
                    t.is_own() && (t.in_place() || t.owned_worker()) && !t.pinned_guest(),
                    "target {name}: toolchains requires an owned host runtime"
                );
            }
            if let Some(manifest) = &t.image_manifest {
                anyhow::ensure!(
                    t.pinned_container() && crate::worker_container::valid_image(manifest),
                    "target {name}: image_manifest needs a container target and a complete sha256: digest"
                );
            }
            if t.worker_vm() {
                crate::worker_vm::validate(t).with_context(|| format!("target {name}"))?;
            }
            if t.worker_container() {
                crate::kind::container::validate_worker(t).with_context(|| format!("target {name}"))?;
            }
            if t.runtime.is_some() || t.egress.is_some() {
                t.connector().capabilities(t).validate_policy(t).with_context(|| format!("target {name}"))?;
            }
            if t.tree.is_some() && !t.owned_worker() && !matches!(t.kind, Kind::Container | Kind::Vm) {
                bail!("target {name}: tree policy requires an owned worker, container or VM");
            }
            if t.worker_queue && !t.connector().capabilities(t).has("worker_queue") {
                bail!("target {name}: worker_queue requires a native owned worker");
            }
            if t.fallbacks.is_some() && t.kind != Kind::Xtd {
                bail!("target {name}: fallbacks require a paired xtd worker");
            }
            if let Some(device) = &t.worker_device {
                anyhow::ensure!(t.worker_queue, "target {name}: worker_device requires worker_queue");
                crate::identity::verifying_key(device)
                    .with_context(|| format!("target {name}: invalid worker_device"))?;
            }
            if t.browser && !t.connector().capabilities(t).has("browser") {
                bail!("target {name}: browser capability requires a machine");
            }
            if !valid_name(name) || name == "auto" {
                bail!("target name {name:?}: use letters, digits, - _ and ., and not \"auto\"");
            }
            let need = |field: &str, v: bool| -> Result<()> {
                if !v {
                    bail!("target {name}: a {} target needs {field}", t.kind.name());
                }
                Ok(())
            };
            if let Some(url) = &t.artifacts_url {
                let parsed = url::Url::parse(url).ok().filter(|u| {
                    matches!(u.scheme(), "https" | "http")
                        && u.has_host()
                        && u.username().is_empty()
                        && u.password().is_none()
                        && u.path() == "/"
                        && u.query().is_none()
                });
                if t.kind != Kind::Circleci || parsed.is_none() {
                    bail!(
                        "target {name}: artifacts_url belongs on a circleci target, as an origin like https://output.circle-artifacts.com"
                    );
                }
            }
            for host in &t.credential_hosts {
                if !t.kind.is_executor()
                    || host.split('.').any(|part| {
                        part.is_empty()
                            || !part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    })
                {
                    bail!("target {name}: credential_hosts needs exact lowercase CI download hosts");
                }
            }
            for name in &t.cache_key_files {
                if name.is_empty() || name.starts_with('/') || name.split('/').any(|p| p == ".." || p.is_empty()) {
                    bail!("cache_key_files: expected a path relative to the workspace, got {name:?}");
                }
            }
            if t.hours.is_some() || t.idle_for.is_some() || t.on_battery.is_some() {
                if !t.in_place() {
                    bail!(
                        "target {name}: hours, idle_for and on_battery belong on a local target or in the worker's queue.toml"
                    );
                }
                crate::availability::validate(t.idle_for, t.on_battery).with_context(|| format!("target {name}"))?;
            }
            if let Some(max_wait) = &t.agent_max_wait {
                duration::parse(max_wait).with_context(|| format!("target {name}: agent_max_wait"))?;
            }
            if (t.reserve != Resources::default() || matches!(t.slots, Some(Slots::Classes(_))))
                && !t.connector().capabilities(t).has("resources")
            {
                bail!("target {name}: reserve and class slots require local or ssh");
            }
            if let Some(Slots::Classes(ref limits)) = t.slots
                && limits.iter().any(|(class, count)| *class == crate::classify::Class::Pass || *count == 0)
            {
                bail!("target {name}: class slots require positive counts for build, test, check or browser");
            }
            if t.capacity() > 65536 {
                bail!("target {name}: too many slots")
            }
            if t.capacity() == 0 {
                bail!("target {name}: slots must be at least 1");
            }
            if !t.host_keys.is_empty() && t.kind != Kind::Ssh {
                bail!("target {name}: host_keys is for ssh targets");
            }
            if t.uptime_max.is_some() && t.kind != Kind::Oracle && !t.connector().metered_machine() {
                bail!("target {name}: uptime_max is for oracle targets or external machines with a watchdog");
            }
            if let Some(m) = t.max_job_minutes {
                if !t.kind.metered() && t.kind != Kind::Oracle {
                    bail!("target {name}: max_job_minutes requires a provider with a job time limit");
                }
                if t.kind.metered() && m <= crate::kind::steps_secs(t) / 60 {
                    bail!("target {name}: max_job_minutes must be more than {}", crate::kind::steps_secs(t) / 60);
                }
            }
            if (!t.offer.is_empty() || !t.fallback_offers.is_empty()) && t.machine.is_none() && t.job_provider.is_none()
            {
                bail!("target {name}: offer requires an external provider");
            }
            match t.kind {
                Kind::Executor => crate::external::executor::validate(t).with_context(|| format!("target {name}"))?,
                Kind::External => crate::external::validate(t).with_context(|| format!("target {name}"))?,
                Kind::Local => {}
                Kind::Vm => crate::kind::vm::validate(t).with_context(|| format!("target {name}"))?,
                Kind::Container => crate::kind::container::validate(t).with_context(|| format!("target {name}"))?,
                Kind::Xtd => {
                    need("worker_device", t.worker_device.is_some())?;
                    need("host", t.host.is_some())?;
                    need("work_dir", t.work_dir.is_some())?;
                    crate::identity::peer::direct::validate(t).with_context(|| format!("target {name}"))?;
                }
                Kind::Ssh | Kind::Oracle => {
                    need("host", t.host.is_some())?;
                    if !t.host_keys.is_empty() {
                        crate::kind::ssh::check_pins(t).with_context(|| format!("target {name}: host_keys"))?;
                    }
                    need("work_dir", t.work_dir.is_some())?;
                    let w = t.work_dir.as_deref().unwrap_or_default();
                    if !w.starts_with('/') {
                        bail!("target {name}: work_dir must be an absolute path");
                    }
                    if t.kind == Kind::Oracle {
                        for (field, v) in [
                            ("instance", &t.instance),
                            ("region", &t.region),
                            ("tenancy", &t.tenancy),
                            ("user", &t.user),
                            ("fingerprint", &t.fingerprint),
                            ("lease", &t.lease),
                        ] {
                            need(field, v.as_deref().is_some_and(|s| !s.trim().is_empty()))?;
                        }
                        need("shapes", !t.shapes.is_empty())?;
                        for (field, v) in [("core_hour", t.core_hour), ("gb_hour", t.gb_hour), ("budget", t.budget)] {
                            need(field, v.is_some_and(|x| x.is_finite() && x >= 0.0))?;
                        }
                        if t.shapes.iter().any(|s| {
                            !(s.ocpus > 0.0 && s.memory_gbs > 0.0 && s.ocpus.is_finite() && s.memory_gbs.is_finite())
                        }) {
                            bail!("target {name}: each shape needs ocpus and memory_gbs above 0");
                        }
                        if t.capacity() != 1 {
                            bail!("target {name}: an oracle target is one machine with one lease: slots = 1");
                        }
                        if t.region
                            .as_deref()
                            .is_some_and(|r| !r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
                        {
                            bail!("target {name}: region looks like eu-frankfurt-1");
                        }
                        for (field, v) in
                            [("lease_ttl", &t.lease_ttl), ("linger", &t.linger), ("uptime_max", &t.uptime_max)]
                        {
                            if let Some(d) = v {
                                crate::duration::parse(d).with_context(|| format!("target {name}: {field}"))?;
                            }
                        }
                        if let Some(max) = t.uptime_max.as_deref().map(crate::duration::parse).transpose()? {
                            use crate::kind::oracle::{MAX_RUN_SECS, START_SECS, STOP_SLACK_SECS};
                            let run = t.max_job_minutes.map_or(MAX_RUN_SECS, |m| m * 60);
                            if max <= START_SECS + run + STOP_SLACK_SECS {
                                bail!(
                                    "target {name}: uptime_max must be longer than starting plus the longest a run may hold it ({})",
                                    crate::duration::format(START_SECS + run + STOP_SLACK_SECS)
                                );
                            }
                        }
                    }
                }
                Kind::Github => {
                    need("repo", t.repo.is_some())?;
                    need("runs_on", t.runs_on.is_some())?;
                }
                Kind::Circleci => {
                    need("project", t.project.is_some())?;
                    need("definition_id", t.definition_id.is_some())?;
                    need("repo (the runs repository) or push_url", t.repo.is_some() || t.push_url.is_some())?;
                    if t.executor.as_deref().is_some_and(|e| e != "docker" && e != "machine") {
                        bail!("target {name}: executor is docker or machine");
                    }
                }
            }
            for key in t.env.keys() {
                if !valid_env_name(key) {
                    bail!("target {name}: {key:?} isn't an environment variable name");
                }
            }
            if let Some(account) = &t.billing {
                t.connector().check_billing(t, account, false).with_context(|| format!("target {name}: billing"))?;
            }
            if let Some(c) = &t.cache
                && !["none", "actions", "sticky", "persistent", "restore"].contains(&c.as_str())
            {
                bail!("target {name}: cache is one of none, actions, sticky, persistent, restore");
            }
        }
        for (group, members) in &self.groups {
            if !valid_name(group) || group == "auto" || self.targets.contains_key(group) {
                bail!("group {group:?}: needs a name of its own, not a target's or \"auto\"");
            }
            for m in members {
                if !self.targets.contains_key(m) {
                    bail!("group {group}: no target named {m}");
                }
            }
        }
        Ok(())
    }

    /// The target names `--target` means: one target, a group's, or every auto target.
    pub fn resolve(&self, spec: &str) -> Result<Vec<String>> {
        if spec == "auto" {
            return Ok(self.targets.iter().filter(|(_, t)| t.auto).map(|(n, _)| n.clone()).collect());
        }
        if self.targets.contains_key(spec) {
            return Ok(vec![spec.to_string()]);
        }
        if let Some(members) = self.groups.get(spec) {
            return Ok(members.clone());
        }
        let names: Vec<&str> = self.targets.keys().chain(self.groups.keys()).map(String::as_str).collect();
        bail!("no target or group named {spec} (there's {})", names.join(", "))
    }

    pub fn target(&self, name: &str) -> Result<&Target> {
        self.targets.get(name).with_context(|| format!("no target named {name}"))
    }
}

pub fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Seconds a request waits before it may pay, or None for never.
pub fn paid_after_secs(policy: &str) -> Result<Option<u64>> {
    let p = policy.trim();
    match p {
        "never" => Ok(None),
        "always" | "ask" => Ok(Some(0)),
        _ => match p.strip_prefix("after ") {
            Some(d) => Ok(Some(duration::parse(d)?)),
            None => bail!("paid is \"never\", \"ask\", \"always\" or \"after <duration>\", not {policy:?}"),
        },
    }
}

/// Does pass_env let this name through? It must match a pattern and no "!pattern".
pub fn passes<S: AsRef<str>>(patterns: &[S], name: &str) -> bool {
    let (deny, allow): (Vec<&str>, Vec<&str>) = patterns.iter().map(|p| p.as_ref()).partition(|p| p.starts_with('!'));
    allow.iter().any(|p| env_pattern_matches(p, name)) && !deny.iter().any(|p| env_pattern_matches(&p[1..], name))
}

/// Does a pass_env pattern (NAME, or a prefix ending in *) match this name?
pub fn env_pattern_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_rechecks_a_catalogue_destination_before_queuing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("targets.toml");
        let original = "[targets.desk]\nkind='local'\ncatalog='local'\n";
        std::fs::write(&path, original).unwrap();
        let mut loaded = Config::parse(original).unwrap();
        loaded.path = path.clone();
        loaded.source_digest = Some(ring::digest::digest(&ring::digest::SHA256, original.as_bytes()));
        let eligible = ["desk".to_string()];
        loaded.check_connections(&eligible).unwrap();
        std::fs::write(&path, "[targets.other]\nkind='local'\n").unwrap();
        assert!(loaded.check_connections(&eligible).is_err());
    }

    const EXAMPLE: &str = r#"
[defaults]
paid = "after 10m"

[targets.laptop]
kind = "local"
slots = 2

[targets.box]
kind = "ssh"
host = "builder@203.0.113.10"
work_dir = "/srv/xt"
slots = 3
arch = "arm64"
env = { CARGO_TARGET_DIR = "{slot_dir}/target" }

[targets.gh]
kind = "github"
repo = "example/xt-runs"
runs_on = "ubuntu-latest"
included_minutes = 2000
auto = false

[groups]
remote = ["box", "gh"]
"#;

    #[test]
    fn reads_the_example() {
        let c = Config::parse(EXAMPLE).unwrap();
        assert_eq!(c.targets.len(), 3);
        assert_eq!(c.resolve("auto").unwrap(), vec!["box", "laptop"]);
        assert_eq!(c.resolve("remote").unwrap(), vec!["box", "gh"]);
        assert_eq!(c.resolve("gh").unwrap(), vec!["gh"]);
        assert!(c.resolve("nope").is_err());
        let b = &c.targets["box"];
        assert!(b.is_own() && b.is_persistent());
        assert_eq!(b.capacity(), 3);
        assert!(b.all_tags().contains(&"arch:arm64".to_string()));
        let g = &c.targets["gh"];
        assert!(!g.is_own() && !g.is_persistent());
        assert_eq!(g.provider_name("gh"), "github");
    }

    #[test]
    fn provider_tags_are_scoped_to_the_offer_and_separate_from_accounting() {
        let cfg = Config::parse(
            r#"
            [providers.github]
            tags = ["default"]
            [providers.studio]
            tags = ["pool=west","sdk=19.2"]
            [targets.a]
            kind = "local"
            provider = "studio"
            tags = ["pool=west","sdk=16.10"]
            browser = true
            [targets.b]
            kind = "github"
            provider = "studio"
            repo = "o/r"
            runs_on = "runner"
            [targets.c]
            kind = "github"
            repo = "o/r"
            runs_on = "runner"
        "#,
        )
        .unwrap();
        let a = &cfg.targets["a"];
        let b = &cfg.targets["b"];
        let c = &cfg.targets["c"];
        assert_eq!(a.provider_name("a"), "own");
        assert_eq!(b.provider_name("b"), "studio");
        assert_eq!(c.provider_name("c"), "github");
        assert_eq!(a.provider_tags, b.provider_tags);
        assert_eq!(a.target_tags(), ["pool=west", "sdk=16.10", "browser"]);
        assert!(b.target_tags().is_empty());
        assert_eq!(a.all_tags().iter().filter(|v| v.as_str() == "pool=west").count(), 1);
        assert!(a.all_tags().contains(&"sdk=16.10".into()));
        assert!(!b.all_tags().contains(&"sdk=16.10".into()));
        assert_eq!(c.provider_tags, ["default"]);
        assert!(Config::parse("[providers.local]\ntags=[]\ntrust='own'\n[targets.a]\nkind='local'").is_err());
    }

    #[test]
    fn refuses_mistakes() {
        assert!(Config::parse("[targets.a]\nkind = \"ssh\"\nhost = \"h\"\n").is_err());
        assert!(Config::parse("[targets.a]\nkind = \"ssh\"\nhost = \"h\"\nwork_dir = \"rel\"\n").is_err());
        let gh = "[targets.a]\nkind = \"github\"\nrepo = \"o/r\"\nruns_on = \"x\"\n";
        assert!(Config::parse(&format!("{gh}max_job_minutes = 30\n")).is_ok());
        let e = Config::parse(&format!("{gh}max_job_minutes = 10\n")).unwrap_err();
        assert!(e.to_string().contains("max_job_minutes must be more than 10"), "{e}");
        let e = Config::parse("[targets.a]\nkind = \"ssh\"\nhost = \"h\"\nwork_dir = \"/w\"\nmax_job_minutes = 60\n")
            .unwrap_err();
        assert!(e.to_string().contains("max_job_minutes requires a provider with a job time limit"), "{e}");
        assert!(Config::parse("[targets.a]\nkind = \"local\"\nslotz = 2\n").is_err());
        assert!(Config::parse("[targets.auto]\nkind = \"local\"\n").is_err());
        assert!(Config::parse("[targets.a]\nkind = \"local\"\n[groups]\ng = [\"b\"]\n").is_err());
        assert!(Config::parse("[defaults]\npaid = \"sometimes\"\n[targets.a]\nkind = \"local\"\n").is_err());
    }

    #[test]
    fn artifacts_url_is_an_origin_on_a_circleci_target() {
        let cci = "[targets.c]\nkind = \"circleci\"\nproject = \"p\"\ndefinition_id = \"d\"\nrepo = \"o/r\"\n";
        let with = |url: &str| Config::parse(&format!("{cci}artifacts_url = \"{url}\"\n"));
        assert!(Config::parse(cci).unwrap().targets["c"].artifacts_url.is_none());
        assert!(with("https://artifacts.studio.example").is_ok());
        assert!(with("http://127.0.0.1:5001").is_ok(), "a local stand-in, as api_url allows");
        for bad in
            ["https://artifacts.studio.example/output", "https://u:p@artifacts.studio.example", "ftp://x.example", "x"]
        {
            let e = with(bad).unwrap_err();
            assert!(e.to_string().contains("artifacts_url belongs on a circleci target"), "{bad}: {e}");
        }
        let gh =
            "[targets.a]\nkind = \"github\"\nrepo = \"o/r\"\nruns_on = \"x\"\nartifacts_url = \"https://x.example\"\n";
        assert!(Config::parse(gh).is_err());
    }

    const ORACLE: &str = "[targets.vm]\nkind = \"oracle\"\ninstance = \"i\"\nregion = \"eu-frankfurt-1\"\ntenancy = \"t\"\n\
        user = \"u\"\nfingerprint = \"f\"\nshapes = [{ ocpus = 16, memory_gbs = 32 }]\ncore_hour = 0.01\ngb_hour = 0.001\n\
        budget = 38.0\ncurrency = \"GBP\"\nlease = \"sudo -n /usr/local/sbin/ci-lease\"\nhost = \"ci@vm\"\nwork_dir = \"/w\"\n";

    #[test]
    fn an_oracle_target_is_offsite_costs_money_and_keeps_its_build() {
        let c = Config::parse(ORACLE).unwrap();
        let t = &c.targets["vm"];
        assert!(t.kind.is_offsite() && !t.kind.is_executor());
        assert!(!t.is_own() && t.is_persistent() && t.hard_cap());
        assert_eq!(t.capacity(), 1);
        assert_eq!(t.allowance(), 38.0);
        assert_eq!(t.token_sources().len(), 1, "its API key");
        assert!(t.all_tags().contains(&"kind:oracle".to_string()));
    }

    #[test]
    fn an_oracle_target_refuses_what_it_cant_run_with() {
        for field in
            ["instance", "region", "tenancy", "user", "fingerprint", "lease", "shapes", "budget", "core_hour", "host"]
        {
            let text: String =
                ORACLE.lines().filter(|l| !l.starts_with(&format!("{field} ="))).map(|l| format!("{l}\n")).collect();
            let e = Config::parse(&text).unwrap_err();
            assert!(e.to_string().contains(&format!("needs {field}")), "{field}: {e}");
        }
        let e = Config::parse(&format!("{ORACLE}slots = 2\n")).unwrap_err();
        assert!(e.to_string().contains("slots = 1"), "{e}");
        let e = Config::parse(&ORACLE.replace("budget = 38.0", "budget = -1.0")).unwrap_err();
        assert!(e.to_string().contains("needs budget"), "{e}");
        let e = Config::parse(&ORACLE.replace("ocpus = 16", "ocpus = 0")).unwrap_err();
        assert!(e.to_string().contains("ocpus and memory_gbs above 0"), "{e}");
        let e = Config::parse(&ORACLE.replace("eu-frankfurt-1", "evil.example.com/x")).unwrap_err();
        assert!(e.to_string().contains("region looks like"), "{e}");
        let e = Config::parse(&format!("{ORACLE}linger = \"soon\"\n")).unwrap_err();
        assert!(format!("{e:#}").contains("linger"), "{e:#}");
        assert!(Config::parse(&format!("{ORACLE}max_job_minutes = 30\n")).is_ok(), "a run's cap, any length");
        assert!(Config::parse(&format!("{ORACLE}uptime_max = \"12h\"\n")).is_ok());
        // A machine just started must have room for the longest run: 3 min to start, 4 h, 90 s.
        let e = Config::parse(&format!("{ORACLE}uptime_max = \"4h\"\n")).unwrap_err();
        assert!(
            e.to_string()
                .contains("uptime_max must be longer than starting plus the longest a run may hold it (4h04m)"),
            "{e}"
        );
        assert!(Config::parse(&format!("{ORACLE}max_job_minutes = 60\nuptime_max = \"2h\"\n")).is_ok());
        let e = Config::parse(&format!("{ORACLE}uptime_max = \"half a day\"\n")).unwrap_err();
        assert!(format!("{e:#}").contains("uptime_max"), "{e:#}");
        let e = Config::parse("[targets.b]\nkind = \"ssh\"\nhost = \"h\"\nwork_dir = \"/w\"\nuptime_max = \"12h\"\n")
            .unwrap_err();
        assert!(e.to_string().contains("uptime_max is for oracle targets"), "{e}");
    }

    #[test]
    fn paid_policies() {
        assert_eq!(paid_after_secs("never").unwrap(), None);
        assert_eq!(paid_after_secs("always").unwrap(), Some(0));
        assert_eq!(paid_after_secs("after 10m").unwrap(), Some(600));
    }

    #[test]
    fn env_patterns() {
        assert!(env_pattern_matches("APP_*", "APP_URL"));
        assert!(!env_pattern_matches("APP_*", "OTHER"));
        assert!(env_pattern_matches("HOME", "HOME"));
        assert!(!env_pattern_matches("HOME", "HOMER"));
        assert!(valid_env_name("_A1") && !valid_env_name("1A") && !valid_env_name("A-B"));
        let p = ["APP_*", "!APP_SKIP", "HOME"];
        assert!(passes(&p, "APP_URL") && passes(&p, "HOME"));
        assert!(!passes(&p, "APP_SKIP") && !passes(&p, "OTHER"));
    }
}
