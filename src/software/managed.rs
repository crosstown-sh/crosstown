//! Explicit jobs can use tools from a catalogue owned by this machine.
//! A ticket contains only public version and digest data. The machine
//! resolves it under its own policy before staging any executable.
mod custom;
mod package;
pub(crate) use custom::name as custom_name;

use super::{COMMANDS, Inventory, Probe, Requirements, VersionProbe, project};
use crate::{proc, state::State};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::Path,
    time::Instant,
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub(crate) tool: String,
    pub(crate) version: String,
    sha256: String,
    policy: String,
}

fn detector(name: &str) -> Result<VersionProbe> {
    COMMANDS
        .iter()
        .copied()
        .find(|(n, _, _)| *n == name && *n != "xcode")
        .context("tool unavailable for automatic provisioning")
}

fn numeric(v: &str) -> bool {
    v.len() <= 48 && v.contains('.') && v.split('.').all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
}
fn hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalogue {
    #[serde(default)]
    package: Vec<Package>,
    #[serde(default)]
    probe: Vec<custom::Installed>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    tool: String,
    version: String,
    sha256: String,
    source: String,
    #[serde(default)]
    format: Format,
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    also: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version_arg: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Format {
    #[default]
    Binary,
    Zip,
}

impl Package {
    fn command(&self) -> Result<(&str, &str)> {
        if custom_name(&self.tool) {
            return Ok((&self.tool, custom::argument(self.version_arg.as_deref())?));
        }
        let (_, bins, arg) = detector(&self.tool)?;
        ensure!(self.version_arg.is_none(), "cannot override built-in version argument");
        Ok((bins[0], arg))
    }
    fn offer(&self) -> Result<Offer> {
        let digest = ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(self)?);
        Ok(Offer {
            tool: self.tool.clone(),
            version: self.version.clone(),
            sha256: self.sha256.clone(),
            policy: crate::identity::hex(digest.as_ref()),
        })
    }
    fn validate(&self) -> Result<()> {
        self.command()?;
        ensure!(numeric(&self.version) && hash(&self.sha256), "expected exact tool version and lowercase SHA-256");
        ensure!(self.source.len() <= 4096 && !self.source.contains(char::is_control), "invalid tool source");
        if !Path::new(&self.source).is_absolute() {
            let url = url::Url::parse(&self.source).ok().context("expected absolute file path or HTTPS URL")?;
            ensure!(
                url.scheme() == "https"
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
                    && url.query().is_none(),
                "use a public HTTPS tool URL without credentials or query parameters"
            );
        }
        ensure!(self.prefix.is_empty() || crate::results::paths::literal(&self.prefix), "invalid tool archive prefix");
        ensure!(
            matches!(self.format, Format::Zip) || (self.prefix.is_empty() && self.also.is_empty()),
            "only ZIP packages can have extra commands or a prefix"
        );
        ensure!(
            self.also.len() <= 16
                && self.also.iter().all(|v| crate::config::valid_name(v)
                    && !v.starts_with('.')
                    && !COMMANDS.iter().any(|(_, names, _)| names.contains(&v.as_str()))),
            "invalid extra tool command"
        );
        Ok(())
    }
}

fn catalogue(work: &Path) -> Result<Catalogue> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(work.join("toolchains.toml"))
        .context("expected an owner-managed toolchains.toml")?;
    let m = f.metadata()?;
    // SAFETY: geteuid takes no arguments.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        m.is_file() && m.uid() == uid && m.mode() & 0o022 == 0 && m.len() <= 131072,
        "invalid toolchains.toml owner or permissions"
    );
    let mut raw = String::new();
    f.take(131073).read_to_string(&mut raw)?;
    let cfg: Catalogue = toml::from_str(&raw).map_err(|_| anyhow::anyhow!("invalid toolchains.toml"))?;
    custom::validate(&cfg.probe)?;
    let primary: BTreeSet<_> = cfg.package.iter().map(|p| &p.tool).chain(cfg.probe.iter().map(|e| &e.tool)).collect();
    ensure!(cfg.package.len() <= 128, "too many tool packages");
    let mut unique = BTreeSet::new();
    for p in &cfg.package {
        p.validate()?;
        ensure!(p.also.iter().all(|s| !primary.contains(s)), "extra command shadows an inventory tool");
        ensure!(unique.insert((&p.tool, &p.version)), "duplicate tool version in catalogue");
    }
    Ok(cfg)
}

pub fn advertise(work: &Path, inv: &mut Inventory, deadline: Option<Instant>) -> Result<()> {
    let cfg = catalogue(work)?;
    custom::observe(work, &cfg.probe, inv, deadline)?;
    inv.available = cfg
        .package
        .iter()
        .filter(|p| inv.requested.is_empty() || inv.requested.contains(&p.tool))
        .map(Package::offer)
        .collect::<Result<_>>()?;
    Ok(())
}

pub(crate) fn local(
    cfg: &crate::config::Config,
    state: &State,
    demand: &mut crate::admission::Demand,
    deadline: Option<Instant>,
) {
    if let Some(inv) = &mut demand.local_software
        && demand.software.keys().any(|n| cfg.targets.get(n).is_some_and(|t| t.in_place() && t.toolchains))
    {
        // No approval on a missing or malformed catalogue. Installed tools
        // and other candidates still work. An explicit probe reports the error.
        if advertise(&state.root, inv, deadline).is_err() {
            inv.available.clear();
        }
    }
}

// Only a tool constraint (explicit or inferred from a project) can ask
// for a package. Plain capability tags do not trigger installation.
pub(crate) fn select(req: &Requirements, inv: &Inventory, enabled: bool) -> Result<Vec<Offer>, String> {
    let Some(reason) = project::mismatch(req, inv) else { return Ok(Vec::new()) };
    if !enabled || inv.available.is_empty() {
        return Err(reason);
    }
    let mut projected = inv.clone();
    let mut plan = Vec::new();
    for (name, pin) in &req.tools {
        let fits = |version: &str| {
            project::matches_pin(version, pin)
                && req
                    .labels
                    .iter()
                    .filter(|s| s.name == *name)
                    .all(|s| s.satisfied(&req.labels, &[format!("{name}={version}")]))
        };
        if inv.tools.get(name).is_some_and(|v| fits(v)) {
            continue;
        }
        let Some(offer) = inv.available.iter().find(|item| {
            item.tool == *name
                && (detector(name).is_ok() || custom_name(name))
                && numeric(&item.version)
                && hash(&item.sha256)
                && hash(&item.policy)
                && fits(&item.version)
        }) else {
            return Err(reason);
        };
        projected.tools.insert(name.clone(), offer.version.clone());
        plan.push(offer.clone());
    }
    if let Some(reason) = project::mismatch(req, &projected) {
        return Err(reason);
    }
    Ok(plan)
}

// The private directory is reclaimed by the existing supervisor cleanup
// path even after a lost caller. Never add this PATH to Git transfer or xtd.
pub fn prepare(
    work: &Path,
    private: &Path,
    plan: &[Offer],
    deadline: Option<Instant>,
    cancelled: impl Fn() -> bool,
) -> Result<String> {
    if plan.is_empty() {
        return Ok(String::new());
    }
    ensure!(plan.len() <= super::MAX_TOOLS, "too many tools");
    let owner = catalogue(work)?;
    let mut names = BTreeSet::new();
    let mut selected = Vec::new();
    for offer in plan {
        let p = owner
            .package
            .iter()
            .find(|p| p.offer().as_ref().ok() == Some(offer))
            .context("tool package no longer authorised")?;
        let (exe, arg) = p.command()?;
        ensure!(names.insert(exe) && p.also.iter().all(|a| names.insert(a.as_str())), "conflicting tool commands");
        selected.push((p, exe, arg));
    }
    let check = || -> Result<()> {
        proc::check(deadline)?;
        ensure!(!cancelled(), "tool provisioning cancelled");
        Ok(())
    };
    check()?;
    let root = private.join("tools");
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let root = root.canonicalize()?;
    let bin = root.join("bin");
    let path = bin.to_str().context("invalid tool directory")?;
    ensure!(!path.contains(':') && !path.contains(char::is_control), "tool directory cannot be added to PATH");
    fs::create_dir(&bin)?;
    let cache = work.join("toolchain-cache");
    fs::DirBuilder::new().mode(0o700).recursive(true).create(&cache)?;
    ensure!(fs::symlink_metadata(&cache)?.is_dir(), "invalid toolchain cache");
    let recheck = || -> Result<()> {
        let latest = catalogue(work)?;
        ensure!(
            plan.iter().all(|o| latest.package.iter().any(|p| p.offer().as_ref().ok() == Some(o))),
            "tool approval changed"
        );
        check()
    };
    for (pkg, exe, arg) in selected {
        check()?;
        let home = root.join(&pkg.tool);
        fs::create_dir(&home)?;
        package::stage(&cache, &home, pkg, exe, deadline, &check)
            .with_context(|| format!("preparing {}@{}", pkg.tool, pkg.version))?;
        // Even a version probe executes code. Recheck after fetching.
        recheck()?;
        let executable = home.join("bin").join(exe);
        let probe = Probe::new(None, deadline)?;
        let verified = probe.output(&executable, &[arg]).and_then(|text| super::parse_version(&pkg.tool, &text));
        ensure!(
            verified.as_ref() == Some(&pkg.version),
            "{} did not report approved version {}",
            pkg.tool,
            pkg.version
        );
        for command in std::iter::once(exe).chain(pkg.also.iter().map(String::as_str)) {
            let src = home.join("bin").join(command);
            let m = fs::symlink_metadata(&src).context("missing packaged command")?;
            ensure!(m.is_file() && m.mode() & 0o111 != 0, "not an executable tool");
            std::os::unix::fs::symlink(src, bin.join(command))?;
        }
    }
    recheck()?;
    Ok(format!("\nexport PATH={}:\"$PATH\"\n", crate::command::quote(path)))
}
