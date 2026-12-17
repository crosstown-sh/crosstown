//! Member-only onboarding. Discovery supplies names, never a transport command.
//! Validate the combined config before publishing any part of a batch.
mod adapter;
mod cloud;
pub(crate) mod connections;
pub(crate) mod discovery;
pub(crate) mod finder;
pub(crate) mod health;
pub(crate) mod manage;
pub(crate) mod tailnet;
use crate::config::{self, Config};
use anyhow::{Context, Result, ensure};
use clap::Args;
use ring::hmac;
use serde_json::json;
use std::time::{Duration, Instant};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use toml::{Table, Value};

// Explicit, static messages that may be returned to a console. Never use raw
// parser diagnostics because they can include private configuration lines.
#[derive(Debug)]
struct Hint(&'static str);
impl std::fmt::Display for Hint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Hint {}
pub fn explanation(err: &anyhow::Error) -> &'static str {
    err.downcast_ref::<Hint>()
        .map_or("Check the target fields and provider configuration, then preview again.", |hint| hint.0)
}

#[derive(Args)]
#[command(group(clap::ArgGroup::new("source").required(true).args(["local","ssh","direct","from"])))]
pub struct Add {
    /// Target name
    name: String,
    /// Run on this machine
    #[arg(long)]
    local: bool,
    /// Accept new local work only during HH:MM-HH:MM UTC (may span midnight)
    #[arg(long, conflicts_with_all = ["ssh", "direct", "from"])]
    hours: Option<String>,
    /// Wait for this much idle time before admitting new local work (e.g. 10m)
    #[arg(long, conflicts_with_all = ["ssh", "direct", "from"])]
    idle_for: Option<String>,
    /// Admit new local work only on confirmed mains power
    #[arg(long, conflicts_with_all = ["ssh", "direct", "from"])]
    mains_only: bool,
    /// SSH alias or user@host
    #[arg(long, requires = "work_dir")]
    ssh: Option<String>,
    /// Paired worker IP:PORT, discover on the LAN, or relay://IP:PORT
    #[arg(long, value_name = "ADDRESS", requires_all = ["work_dir", "worker_device"])]
    direct: Option<String>,
    /// Next address for this same peer if TCP is unreachable. Repeat in order, with a relay last
    #[arg(long, requires = "direct", value_name = "ADDRESS")]
    fallback: Vec<String>,
    /// Pinned public key printed by xtd peer
    #[arg(long, requires = "direct")]
    worker_device: Option<String>,
    /// Read a trusted TOML target body for any configured connector
    #[arg(long)]
    from: Option<PathBuf>,
    /// Add a new shared provider body with this target. Use its name in the target's provider field
    #[arg(long, requires = "from")]
    provider_from: Option<PathBuf>,
    /// Absolute checkout root on the worker
    #[arg(long, conflicts_with_all = ["local", "from"])]
    work_dir: Option<String>,
    #[command(flatten)]
    options: Options,
}

#[derive(Args)]
pub struct Import {
    /// Exact names to add. Omit to list candidates without writing
    names: Vec<String>,
    /// Read literal Host aliases from this file (default ~/.ssh/config)
    #[arg(long, group = "source")]
    ssh_config: Option<PathBuf>,
    /// Read MagicDNS names from tailscale status --json
    #[arg(long, group = "source")]
    tailnet: bool,
    /// Absolute checkout root, required when adding hosts
    #[arg(long)]
    work_dir: Option<String>,
    #[command(flatten)]
    options: Options,
}

#[derive(Args)]
struct Options {
    /// Number of slots
    #[arg(long)]
    slots: Option<u32>,
    /// Extra capability label (repeatable)
    #[arg(long = "tag")]
    tags: Vec<String>,
    /// Include this target in automatic placement (default for --local)
    #[arg(long)]
    auto: bool,
    /// Validate and preview without writing
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

fn literal(name: &str) -> bool {
    config::valid_name(name) && name != "auto" && !name.starts_with(['-', '.'])
}

fn safe_host(host: &str) -> bool {
    let (user, address) = host.split_once('@').map_or((None, host), |(u, h)| (Some(u), h));
    user.is_none_or(|u| config::valid_name(u) && !u.starts_with(['-', '.']))
        && ((config::valid_name(address) && !address.starts_with(['-', '.']))
            || address.parse::<std::net::Ipv6Addr>().is_ok())
}

fn ssh(host: &str, root: &str) -> Result<Table> {
    ensure!(safe_host(host), Hint("expected a literal SSH alias or user@host"));
    check_work_dir(root)?;
    Ok(Table::from_iter([
        ("kind".to_string(), Value::from("ssh")),
        ("host".to_string(), Value::from(host)),
        ("work_dir".to_string(), Value::from(root)),
    ]))
}

fn check_work_dir(root: &str) -> Result<()> {
    ensure!(
        root.starts_with('/')
            && !root.chars().any(char::is_control)
            && root.split('/').any(|s| !s.is_empty())
            && !root.split('/').any(|s| matches!(s, "." | "..")),
        Hint("choose a dedicated absolute work directory on the SSH host")
    );
    Ok(())
}

fn direct(name: String, host: String, root: String, device: String, fallbacks: Option<Vec<String>>) -> Result<Change> {
    let source = crate::identity::peer::direct::review(&device)
        .context(Hint("Choose another device on the current signed roster."))?;
    ensure!(
        crate::identity::peer::direct::valid_address(&host),
        Hint("Enter discover, a private IP address and port, or relay://IP:PORT.")
    );
    let mut body = Table::from_iter([
        ("kind".to_owned(), Value::from("xtd")),
        ("worker_queue".to_owned(), Value::from(true)),
        ("worker_device".to_owned(), Value::from(device)),
        ("host".to_owned(), Value::from(host)),
        ("work_dir".to_owned(), Value::from(root)),
    ]);
    if let Some(fallbacks) = fallbacks {
        body.insert("fallbacks".into(), Value::Array(fallbacks.into_iter().map(Value::from).collect()));
    }
    let mut change = Change::single(name, body, None)?;
    change.source = source;
    Ok(change)
}

fn local_body(hours: Option<String>, idle_for: Option<String>, mains_only: bool) -> Result<Table> {
    let mut body =
        Table::from_iter([("kind".to_string(), Value::from("local")), ("catalog".to_string(), Value::from("local"))]);
    if let Some(value) = hours {
        crate::time::Hours::parse(&value)
            .context(Hint("Use HH:MM-HH:MM in UTC with different start and end times."))?;
        body.insert("hours".into(), Value::from(value));
    }
    if let Some(value) = idle_for {
        crate::duration::parse(&value).context(Hint("Enter an idle duration such as 10m."))?;
        body.insert("idle_for".into(), Value::from(value));
    }
    if mains_only {
        body.insert("on_battery".into(), Value::Boolean(false));
    }
    Ok(body)
}

pub fn add(args: Add) -> Result<i32> {
    if let Some(address) = args.direct {
        let change = direct(
            args.name,
            address,
            args.work_dir.context("missing --work-dir")?,
            args.worker_device.context("missing --worker-device")?,
            (!args.fallback.is_empty()).then_some(args.fallback),
        )?;
        return publish(change, &args.options, false);
    }
    let body = if let Some(path) = args.from {
        // A body can contain credentials. Don't echo TOML source lines on errors.
        read_body(&path)?
    } else if let Some(host) = args.ssh {
        ssh(&host, args.work_dir.as_deref().context("missing --work-dir")?)?
    } else {
        ensure!(args.local, "choose --local, --ssh, --direct or --from");
        local_body(args.hours, args.idle_for, args.mains_only)?
    };
    let provider = args.provider_from.map(|path| read_body(&path)).transpose()?;
    publish(Change::single(args.name, body, provider)?, &args.options, args.local)
}

fn aliases(text: &str) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        let Some((keyword, rest)) = line.split_once([' ', '\t', '=']) else { continue };
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        let names = rest.trim_start().trim_start_matches('=').trim();
        // Don't interpret patterns, negation, quotes, escapes, Include or Match exec.
        if names.contains(['!', '"', '\'', '\\']) {
            continue;
        }
        for name in names.split_ascii_whitespace().filter(|n| literal(n)) {
            found.insert(name.to_owned(), name.to_owned());
        }
    }
    found
}

fn peers() -> Result<BTreeMap<String, String>> {
    tailnet::names().context("running tailscale status --json")
}

struct Discovery {
    candidates: BTreeMap<String, String>,
    // HostName, User and other directives can change without changing an alias.
    source: Vec<u8>,
}

fn discover(tailnet: bool, file: Option<PathBuf>) -> Result<Discovery> {
    if tailnet {
        return Ok(Discovery { candidates: peers()?, source: Vec::new() });
    }
    let default_path = file.is_none();
    let path = file.unwrap_or_else(|| config::home().join(".ssh/config"));
    let input = match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path) {
        Ok(input) => input,
        Err(e) if default_path && e.kind() == ErrorKind::NotFound => {
            return Ok(Discovery { candidates: BTreeMap::new(), source: Vec::new() });
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    ensure!(input.metadata()?.is_file(), "expected an SSH config file");
    let mut text = String::new();
    const LIMIT: u64 = 4 * 1024 * 1024;
    input.take(LIMIT + 1).read_to_string(&mut text)?;
    ensure!(text.len() <= LIMIT as usize, "SSH config exceeds 4 MiB");
    Ok(Discovery { candidates: aliases(&text), source: text.into_bytes() })
}

pub fn import(args: Import) -> Result<i32> {
    let discovery = discover(args.tailnet, args.ssh_config)?;
    let candidates = &discovery.candidates;
    if args.names.is_empty() {
        if args.options.json {
            println!("{}", json!({"version":1,"candidates":candidates}));
        } else {
            for (name, host) in candidates {
                println!("{name}\t{host}")
            }
        }
        return Ok(0);
    }
    let root = args.work_dir.context("specify --work-dir to add SSH hosts")?;
    publish(discovery.select(args.names, &root)?, &args.options, false)
}

impl Discovery {
    fn select(self, names: Vec<String>, root: &str) -> Result<Change> {
        ensure!(!names.is_empty() && names.len() <= 256, Hint("select between 1 and 256 hosts"));
        let mut candidates = self.candidates;
        let mut targets = BTreeMap::new();
        for name in names {
            let host = candidates.remove(&name).with_context(|| format!("unknown or repeated host {name:?}"))?;
            targets.insert(name, ssh(&host, root)?);
        }
        Ok(Change { entries: targets, provider: None, source: self.source })
    }
}

fn read_body(path: &Path) -> Result<Table> {
    toml::from_str(&fs::read_to_string(path)?).map_err(|_| anyhow::anyhow!("invalid TOML in {}", path.display()))
}

struct Change {
    entries: BTreeMap<String, Table>,
    provider: Option<(String, Table)>,
    source: Vec<u8>,
}

impl Change {
    fn single(name: String, body: Table, provider: Option<Table>) -> Result<Self> {
        let provider = if let Some(p) = provider {
            let id = body
                .get("provider")
                .and_then(Value::as_str)
                .filter(|s| literal(s))
                .context(Hint("set the target's provider name"))?;
            Some((id.to_string(), p))
        } else {
            None
        };
        Ok(Self { entries: BTreeMap::from([(name, body)]), provider, source: Vec::new() })
    }
}

// Keep all existing bytes, including comments, key order and trailing whitespace.
// Serialize additions separately so dotted names and arbitrary values stay data.
fn append(
    old: &str,
    entries: &mut BTreeMap<String, Table>,
    provider: Option<(String, Table)>,
    opts: &Options,
    local: bool,
) -> Result<(String, Vec<serde_json::Value>)> {
    let mut targets = Table::new();
    let existing = toml::from_str::<Table>(old).map_err(|_| anyhow::anyhow!("invalid existing TOML"))?;
    for (name, body) in entries.iter_mut() {
        ensure!(
            literal(name),
            Hint("Use a target name beginning with a letter, digit or underscore. The name auto is reserved.")
        );
        for section in ["targets", "groups"] {
            ensure!(
                existing.get(section).and_then(|table| table.get(name)).is_none(),
                Hint("This name already exists in targets or groups.")
            );
        }
        if let Some(slots) = opts.slots {
            body.insert("slots".into(), Value::from(i64::from(slots)));
        }
        if !opts.tags.is_empty() {
            let tags =
                body.entry("tags").or_insert(Value::Array(vec![])).as_array_mut().context("tags must be a list")?;
            for tag in &opts.tags {
                ensure!(
                    !tag.chars().any(char::is_whitespace)
                        && !tag.chars().any(char::is_control)
                        && !tag.contains(['<', '>'])
                        && !tag.contains("==")
                        && crate::tags::Selector::parse(tag).is_some(),
                    Hint("Use a label or key=value for each capability.")
                );
                tags.push(Value::from(tag.clone()));
            }
        }
        if opts.auto {
            body.insert("auto".into(), Value::Boolean(true));
        }
        body.entry("auto").or_insert(Value::Boolean(local));
        targets.insert(name.clone(), Value::Table(std::mem::take(body)));
    }
    let mut additions = Table::from_iter([("targets".to_owned(), Value::Table(targets))]);
    if let Some((id, body)) = provider {
        ensure!(
            existing.get("providers").and_then(|table| table.get(&id)).is_none(),
            Hint("provider already configured")
        );
        // A definition must never silently change another target's tags or adapter.
        let current =
            Config::parse_for_console(old, true).context("check the current config before adding a provider")?;
        ensure!(
            !current.targets.values().any(|t| t.provider_key() == id),
            Hint("provider already used by an existing target")
        );
        additions.insert("providers".to_owned(), Value::Table(Table::from_iter([(id, Value::Table(body))])));
    }
    let next = format!("{old}{}{}", if old.is_empty() { "" } else { "\n\n" }, toml::to_string(&additions)?);
    let cfg = Config::parse(&next).map_err(|err| {
        if let Some(e) = err.downcast_ref::<toml::de::Error>() {
            anyhow::anyhow!("invalid combined config: {}", e.message())
        } else {
            err
        }
    })?;
    let mut rows = vec![];
    for name in entries.keys() {
        let t = cfg.target(name)?;
        let mut row = json!({"name":name,"kind":t.kind.name(),"slots":t.capacity(),"auto":t.auto,"tags":t.all_tags(),
            "host":t.host,"work_dir":t.work_dir,"provider":t.provider_key()});
        if cfg.intercept.permits(name, t) {
            row["receives_overflow"] = json!(true);
        }
        if t.catalog.is_some() && !t.offer.is_empty() {
            row["offers"] = json!(connections::display_offers(t));
        }
        if t.catalog.is_some() && t.kind == crate::config::Kind::Github {
            row["github"] = json!({"repo":t.repo,"branch":t.branch,"runner":t.runs_on,"minute_rate":t.rate(),
             "client_id":t.github_app.as_ref().map(|a|&a.client_id),
             "installation_id":t.github_app.as_ref().and_then(|a|a.installation_id).map(|n|n.to_string())});
        }
        if t.in_place() {
            for key in ["hours", "idle_for", "on_battery"] {
                if let Some(value) = additions["targets"][name].get(key) {
                    row[key] = json!(value);
                }
            }
        }
        if let Some(device) = &t.worker_device {
            row["worker_device"] = json!(device);
            if let Some(fallbacks) = &t.fallbacks {
                row["fallbacks"] = json!(fallbacks);
            }
        }
        if t.toolchains {
            row["toolchains"] = json!(true);
        }
        if !t.host_keys.is_empty() {
            let prints: Vec<String> =
                t.host_keys.iter().filter_map(|k| crate::kind::ssh::host_key_fingerprint(k).ok()).collect();
            row["host_keys"] = json!(prints);
        }
        if let Some(vm) = crate::kind::vm::describe(t) {
            row["vm_image"] = vm;
        } else if t.worker_vm() {
            row["worker_vm_image"] = json!(t.image);
        }
        if t.pinned_container() {
            row["container_image"] = json!(t.image);
            if let Some(manifest) = &t.image_manifest {
                row["image_manifest"] = json!(manifest);
            }
        }
        if let Some(runtime) = &t.runtime {
            row["minimum_runtime"] = json!(runtime);
        }
        if let Some(review) = crate::secrets::provider_review(t) {
            row["provider_secrets"] = review;
        }
        if let Some(egress) = &t.egress {
            row["egress"] = json!(egress);
        }
        if let Some(login) = &t.login {
            row["login"] = login.summary();
        }
        if let Some(details) = adapter::review(name, t) {
            row["adapter_limits"] = details;
        }
        if t.warm > 0 {
            row["warm"] = json!(t.warm);
            row["warm_hours"] = json!(t.warm_hours);
        }
        if t.included_only() {
            row["included_only"] = json!(true);
        }
        rows.push(row);
    }
    Ok((next, rows))
}

pub(crate) fn read(path: &Path) -> Result<Option<String>> {
    let mut file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == unsafe { libc::geteuid() }
            && !meta.permissions().readonly(),
        "expected a writable regular config owned by this user, without hard links"
    );
    let mut old = String::new();
    file.read_to_string(&mut old)?;
    Ok(Some(old))
}

fn console_config(path: PathBuf, text: &str) -> Result<Config> {
    let mut cfg = Config::parse_for_console(text, true)?;
    cfg.path = path;
    Ok(cfg)
}

// A shim review binds the complete file, including placement settings. A
// target edit through this process or a different xt must not interleave.
pub(crate) fn with_config<T>(writing: bool, f: impl FnOnce(&Config, &str) -> Result<T>) -> Result<T> {
    let path = config::config_path();
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let _guard = if writing && parent.try_exists()? { Some(lock_dir(parent)?) } else { None };
    let raw = read(&path)?.unwrap_or_default();
    let cfg = console_config(path, &raw)?;
    f(&cfg, &raw)
}

struct Review<'a> {
    key: &'a hmac::Key,
    request: &'a [u8],
    expected: Option<&'a str>,
}

// The parent stays stable across renames, even for callers using separate state directories.
pub(crate) fn lock_dir(parent: &Path) -> Result<File> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    let file = File::open(parent)?;
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => crate::proc::sleep(Duration::from_millis(25), Some(until))?,
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    Ok(file)
}

fn transact(mut change: Change, opts: &Options, local: bool, review: Option<Review<'_>>) -> Result<serde_json::Value> {
    let path = config::config_path();
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut dir = if !opts.dry_run && review.is_none() { Some(lock_dir(parent)?) } else { None };
    let old = read(&path).with_context(|| format!("reading {}", path.display()))?;
    let provider = change.provider.as_ref().map(|(id, _)| id.clone());
    let (text, rows) = append(old.as_deref().unwrap_or_default(), &mut change.entries, change.provider, opts, local)?;
    let mut result = json!({"version":1,"written":!opts.dry_run,"config":path,"targets":rows,"new_provider":provider});
    if let Some(review) = review {
        let mut mac = hmac::Context::with_key(review.key);
        for chunk in [review.request, &change.source, text.as_bytes(), &[u8::from(old.is_some())]] {
            mac.update(&(chunk.len() as u64).to_be_bytes());
            mac.update(chunk);
        }
        let token = crate::identity::hex(mac.sign().as_ref());
        if !opts.dry_run {
            use subtle::ConstantTimeEq;
            ensure!(
                review.expected.is_some_and(|r| bool::from(r.as_bytes().ct_eq(token.as_bytes()))),
                "preview changed"
            );
        }
        result["revision"] = token.into();
    }
    if !opts.dry_run && dir.is_none() {
        // A rejected web review must not even create the config directory.
        dir = Some(lock_dir(parent)?);
    }
    if let Some(dir) = dir {
        persist(&path, &dir, old.as_deref(), &text)?;
    }
    Ok(result)
}

pub(crate) fn persist(path: &Path, dir: &File, old: Option<&str>, text: &str) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    if old.is_some() {
        ensure!(read(path)?.as_deref() == old, "config changed while editing");
        tmp.persist(path)?;
    } else {
        tmp.persist_noclobber(path)?;
    }
    dir.sync_all()?;
    Ok(())
}

fn publish(change: Change, opts: &Options, local: bool) -> Result<i32> {
    let result = transact(change, opts, local, None)?;
    if opts.json {
        println!("{result}");
    } else {
        for row in result["targets"].as_array().unwrap() {
            println!(
                "{} {} ({}, slots {}, auto {}) in {}",
                if opts.dry_run { "Would add" } else { "Added" },
                row["name"].as_str().unwrap(),
                row["kind"].as_str().unwrap(),
                row["slots"],
                row["auto"],
                result["config"].as_str().unwrap_or_default()
            );
            if row["receives_overflow"] == true {
                println!("  Worker overflow is on. Eligible intercepted commands can send source here.");
            }
            if !row["host"].is_null() {
                println!("  Host {}  Directory {}", row["host"], row["work_dir"]);
                if let Some(addresses) = row["fallbacks"].as_array() {
                    for address in addresses {
                        println!("  Fallback {address}");
                    }
                }
            }
            if let Some(key) = row["worker_device"].as_str() {
                println!("  Worker public key {key}");
            }
            for key in row["host_keys"].as_array().into_iter().flatten() {
                println!("  Host key from your tailnet {}", key.as_str().unwrap_or_default());
            }
            println!("  Provider {}  Tags {}", row["provider"], row["tags"]);
            if let Some(offers) = row["offers"].as_array() {
                for (i, offer) in offers.iter().enumerate() {
                    println!("  Offer {}  {}", i + 1, offer);
                }
                if offers.len() > 1 {
                    println!("  {}", connections::OFFER_CHECK);
                }
            }
            if let Some(gh) = row.get("github") {
                println!(
                    "  GitHub {} on {} · {} · {} included minutes per runner minute",
                    gh["repo"], gh["branch"], gh["runner"], gh["minute_rate"]
                );
                if let Some(client) = gh["client_id"].as_str() {
                    let name = row["name"].as_str().unwrap();
                    println!(
                        "  Project App {client} · xt setup github --target {name} --store-key < /private/path/to/app.pem"
                    );
                    println!("  From the matching checkout, run xt setup github --target {name} --install");
                }
                println!("  Review the workflow with xt setup github");
            }
            if let Some(hours) = row["hours"].as_str() {
                println!("  Hours {hours} UTC");
            }
            if let Some(idle) = row["idle_for"].as_str() {
                println!("  Wait for {idle} idle");
            }
            if row["on_battery"] == false {
                println!("  Mains power required");
            }
            if row["toolchains"] == true {
                println!("  May stage owner-approved tools for explicit jobs");
            }
            if let Some(vm) = row.get("vm_image") {
                crate::kind::vm::print_image(vm);
            }
            if let Some(image) = row["worker_vm_image"].as_str() {
                println!("  Offline worker VM requested  {image}");
            }
            if let Some(image) = row["container_image"].as_str() {
                println!("  Image {image}");
                if let Some(manifest) = row["image_manifest"].as_str() {
                    println!("  May download pinned manifest {manifest} before launch");
                }
                if row.get("egress").is_none() {
                    println!("  Network: engine bridge");
                }
            }
            if let Some(runtime) = row["minimum_runtime"].as_str() {
                println!("  Minimum runtime: {runtime}");
            }
            if let Some(secrets) = row["provider_secrets"].as_object() {
                println!("  Provider secrets allowed  {}", secrets["allowed"]);
                println!("  Supplied on every run  {}", secrets["defaults"]);
            }
            if let Some(hosts) = row["egress"].as_array() {
                if hosts.is_empty() {
                    println!("  Outbound hosts: none");
                } else {
                    println!("  Outbound hosts: {}", row["egress"]);
                }
            }
            if let Some(name) = row["login"]["provider"].as_str() {
                let opt = if row["login"]["method"] == "stdin" { " --token-stdin" } else { "" };
                println!("  Provider access  xt login {name}{opt}");
            }
            if let Some(limits) = row.get("adapter_limits") {
                adapter::print(limits);
            } else if let Some(n) = row["warm"].as_u64() {
                println!(
                    "  Warm pool  {n} slots, {} UTC. Start explicitly with xt warm. Idle time uses minutes.",
                    row["warm_hours"].as_str().unwrap_or("all day")
                );
            }
            if row["included_only"] == true {
                println!("  Included minutes only");
            }
        }
    }
    Ok(0)
}

// Never accept local file paths to read over HTTP. The administrator supplies
// the exact TOML body in the request. Errors must not echo credential values.
#[derive(serde::Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
enum Source {
    Catalog {
        setup: connections::Setup,
    },
    Local {
        name: String,
        hours: Option<String>,
        idle_for: Option<String>,
        #[serde(default)]
        mains_only: bool,
    },
    Ssh {
        name: String,
        host: String,
        work_dir: String,
    },
    Direct {
        name: String,
        host: String,
        work_dir: String,
        worker_device: String,
        fallbacks: Option<Vec<String>>,
    },
    Aliases {
        names: Vec<String>,
        work_dir: String,
    },
    Tailnet {
        names: Vec<String>,
        work_dir: String,
    },
    /// Machines found and checked by the finder, each with its own settings.
    Machines {
        from: connections::Inventory,
        machines: Vec<finder::Pick>,
        #[serde(default)]
        include_shared: bool,
    },
    Template {
        name: String,
        target: String,
        provider: Option<String>,
    },
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    target: Source,
    slots: Option<u32>,
    #[serde(default)]
    tags: Vec<String>,
    auto: Option<bool>,
}

pub fn candidates(tailnet: bool) -> Result<serde_json::Value> {
    let found = discover(tailnet, None)?;
    Ok(json!({"version":1,"candidates":found.candidates}))
}

pub fn configure(key: &hmac::Key, body: &[u8], expected: Option<&str>) -> Result<serde_json::Value> {
    let req: Request = serde_json::from_slice(body).context(Hint("Check the target fields and slot count."))?;
    ensure!(req.slots != Some(0) && req.slots.is_none_or(|s| s <= 65536), Hint("Choose 1 to 65536 slots."));
    let local = matches!(req.target, Source::Local { .. });
    let is_tailnet = matches!(req.target, Source::Tailnet { .. });
    let mut change = match req.target {
        Source::Catalog { setup } => {
            ensure!(
                req.slots.is_none() && req.tags.is_empty() && req.auto.is_none(),
                Hint("Set slots, placement and tags inside the connection fields.")
            );
            setup.change()?
        }
        Source::Local { name, hours, idle_for, mains_only } => {
            Change::single(name, local_body(hours, idle_for, mains_only)?, None)?
        }
        Source::Direct { name, host, work_dir, worker_device, fallbacks } => {
            direct(name, host, work_dir, worker_device, fallbacks)?
        }
        Source::Ssh { name, host, work_dir } => Change::single(name, ssh(&host, &work_dir)?, None)?,
        Source::Machines { from, machines, include_shared } => {
            ensure!(req.slots.is_none() && req.tags.is_empty(), Hint("Set slots and tags for each machine."));
            finder::change(from, include_shared, machines)?
        }
        Source::Aliases { names, work_dir } | Source::Tailnet { names, work_dir } => discover(is_tailnet, None)
            .context(Hint("Source unavailable. Refresh the host list."))?
            .select(names, &work_dir)?,
        Source::Template { name, target, provider } => {
            let body = toml::from_str(&target).context(Hint("Check the target TOML syntax."))?;
            let provider =
                provider.map(|p| toml::from_str(&p)).transpose().context(Hint("Check the provider TOML syntax."))?;
            Change::single(name, body, provider)?
        }
    };
    for table in change.entries.values_mut() {
        if let Some(auto) = req.auto {
            table.insert("auto".to_owned(), Value::Boolean(auto));
        }
    }
    let opts = Options { slots: req.slots, tags: req.tags, auto: false, dry_run: expected.is_none(), json: true };
    transact(change, &opts, local, Some(Review { key, request: body, expected }))
}
