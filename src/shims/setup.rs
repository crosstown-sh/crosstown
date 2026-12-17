//! The CLI and the console install the same links. A preview never turns
//! interception on. Only the owning executable can edit an installation.
use super::{EXE, SWITCH, TOOLS, is_shim, local};
use crate::{
    command,
    config::Config,
    state::{State, write_atomic},
};
use anyhow::{Context, Result, ensure};
use ring::hmac;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    env, fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, symlink},
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;

#[derive(Default, serde::Serialize)]
struct Resolution<'a> {
    on_path: bool,
    first: Vec<&'a str>,
    shadowed: Vec<&'a str>,
    missing_tool: Vec<&'a str>,
}

pub(super) struct Layout {
    dir: PathBuf,
    exe: PathBuf,
    tools: BTreeSet<String>,
    links: BTreeSet<String>,
    owner: bool,
    enabled: Option<bool>,
    generation: Option<(u64, i64, i64)>,
}

fn printable(path: &Path) -> Result<&str> {
    let text = path.to_str().context("expected a UTF-8 path")?;
    ensure!(!text.chars().any(char::is_control), "unsupported shell path");
    Ok(text)
}

impl Layout {
    // Hold shims.lock from inspection through publication. Check even the
    // entries we won't touch before recommending putting this directory first.
    fn inspect(state: &State, cfg: Option<&Config>) -> Result<Self> {
        let dir = state.root.canonicalize()?.join("shims");
        ensure!(!printable(&dir)?.contains(':'), "cannot add {} to PATH", dir.display());
        let mut tools = BTreeSet::new();
        if let Some(cfg) = cfg {
            tools.extend(TOOLS.iter().map(|t| t.to_string()));
            tools.extend(cfg.intercept.tools.iter().cloned());
        }
        let mut view = Self {
            dir,
            exe: crate::update::launcher(env::current_exe()?.canonicalize()?)?,
            tools,
            links: BTreeSet::new(),
            owner: false,
            enabled: None,
            generation: None,
        };
        let meta = match view.dir.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(view),
            Err(e) => return Err(e.into()),
        };
        // SAFETY: geteuid takes no arguments.
        ensure!(
            meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
            "shims need a private directory at {}",
            view.dir.display()
        );
        for entry in fs::read_dir(&view.dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().into_string().map_err(|_| anyhow::anyhow!("invalid shim name"))?;
            match name.as_str() {
                EXE => {
                    ensure!(
                        path.read_link().ok().as_ref() == Some(&view.exe),
                        "another executable owns {}",
                        path.display()
                    );
                    view.owner = true;
                }
                SWITCH => {
                    let m = path.symlink_metadata()?;
                    ensure!(m.is_file() && m.nlink() == 1 && m.len() <= 8, "invalid shim switch");
                    view.enabled = Some(match fs::read_to_string(&path)?.trim() {
                        "on" => true,
                        "off" => false,
                        _ => anyhow::bail!("invalid shim switch"),
                    });
                    view.generation = Some((m.ino(), m.ctime(), m.ctime_nsec()));
                }
                _ => {
                    ensure!(
                        crate::config::valid_name(&name)
                            && !name.starts_with(['.', '-'])
                            && !matches!(name.as_str(), "xt" | "xtd")
                            && is_shim(&path),
                        "unexpected entry {}",
                        path.display()
                    );
                    view.links.insert(name);
                }
            }
        }
        ensure!(view.owner || (view.links.is_empty() && view.enabled.is_none()), "missing shim executable");
        Ok(view)
    }

    // Only inspect files. A PATH diagnostic must never run a tool from the
    // caller's workspace or trigger setup of a missing SDK.
    fn resolution(&self) -> Resolution<'_> {
        let path = env::var_os("PATH").unwrap_or_default();
        let mut earlier = vec![];
        for p in env::split_paths(&path) {
            if p.canonicalize().is_ok_and(|p| p == self.dir) {
                let mut info = Resolution { on_path: true, ..Default::default() };
                for name in &self.links {
                    if earlier.iter().any(|dir: &PathBuf| super::executable(&dir.join(name))) {
                        info.shadowed.push(name);
                    } else if super::resolve(name.as_ref(), &self.dir.join(name)).is_ok() {
                        info.first.push(name);
                    } else {
                        info.missing_tool.push(name);
                    }
                }
                return info;
            }
            earlier.push(p);
        }
        Resolution::default()
    }

    fn install(&self) -> Result<()> {
        if !self.dir.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(&self.dir)?;
        }
        if !self.owner {
            symlink(&self.exe, self.dir.join(EXE))?;
        }
        // Keep new links in pass-through mode until the last one is ready.
        if self.enabled.is_none() {
            self.toggle(false)?;
        }
        for tool in self.tools.difference(&self.links) {
            symlink(EXE, self.dir.join(tool))?;
        }
        self.toggle(true)
    }

    fn toggle(&self, enabled: bool) -> Result<()> {
        write_atomic(&self.dir.join(SWITCH), if enabled { b"on\n" } else { b"off\n" })?;
        Ok(())
    }

    fn path_export(&self) -> Result<String> {
        Ok(format!("export PATH={}:\"$PATH\"", command::quote(printable(&self.dir)?)))
    }
}

pub(crate) fn setup(cfg: &Config, state: &State) -> Result<i32> {
    local(cfg)?;
    let _lock = state.lock("shims.lock")?;
    let view = Layout::inspect(state, Some(cfg))?;
    view.install()?;
    println!("{}", view.path_export()?);
    Ok(0)
}

pub(crate) fn switch(state: &State, action: &str, json: bool) -> Result<i32> {
    let _lock = state.lock("shims.lock")?;
    let view = Layout::inspect(state, None)?;
    let mut enabled = view.enabled;
    if action != "status" {
        ensure!(view.owner, "run xt setup shims first");
        view.toggle(action == "on")?;
        enabled = Some(action == "on");
    }
    let resolution = view.resolution();
    // A broken config must never prevent switching interception off.
    let save_output = (action == "status").then(|| Config::load().ok().map(|cfg| cfg.intercept.save_output)).flatten();
    if json {
        let mut report =
            json!({"version":1, "directory":view.dir, "enabled":enabled, "links":view.links, "path":resolution});
        if action == "status" {
            report["save_output"] = json!(save_output);
        }
        println!("{report}");
    } else if let Some(on) = enabled {
        println!(
            "shims {} at {} ({})",
            if on { "on" } else { "off" },
            view.dir.display(),
            if resolution.on_path { "on PATH" } else { "not on PATH" }
        );
        if !resolution.shadowed.is_empty() {
            println!("earlier on PATH, bypassing these shims: {}", resolution.shadowed.join(", "));
        }
        if resolution.on_path && resolution.first.is_empty() {
            println!("no tool resolves through these shims to an executable");
        }
    } else {
        println!("shims not installed");
    }
    if !json && let Some(save) = save_output {
        println!("output capture configured: {}", if save { "piped commands only" } else { "off" });
    }
    Ok(0)
}

#[derive(Deserialize, serde::Serialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Action {
    Install,
    Enable,
    Disable,
    CaptureOn,
    CaptureOff,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
    action: Action,
}

impl Layout {
    fn actions(&self, cfg: &Config) -> Vec<Action> {
        let mut allowed = Vec::new();
        if self.enabled == Some(true) {
            allowed.push(Action::Disable);
        }
        if local(cfg).is_ok() {
            if self.enabled.is_none() || !self.tools.is_subset(&self.links) {
                allowed.push(Action::Install);
            } else if self.enabled == Some(false) {
                allowed.push(Action::Enable);
            }
        }
        if cfg.intercept.save_output {
            allowed.push(Action::CaptureOff);
        } else if local(cfg).is_ok() {
            allowed.push(Action::CaptureOn);
        }
        allowed
    }

    // Only static matches. Reviewing config must never dial a machine or
    // infer that the current project, caller or live capacity will fit.
    pub(super) fn routes(cfg: &Config, eligible: &[&String]) -> Vec<Value> {
        if eligible.is_empty() {
            return vec![];
        }
        super::policy::CLASSES
            .into_iter()
            .map(|class| {
                let needs = cfg.intercept.selectors(class);
                let mut targets = Vec::new();
                let mut refused = Vec::new();
                for name in eligible {
                    if !crate::overflow::allows_class(cfg, class) {
                        refused.push(format!("{name} needs declared build outputs"));
                        continue;
                    }
                    let t = &cfg.targets[*name];
                    match cfg.intercept.match_target(class, t) {
                        Ok(_) => targets.push(*name),
                        Err(missing) => refused.push(format!("{name} lacks {missing}")),
                    }
                }
                json!({"class":class,"needs":needs,"targets":targets,"refused":refused})
            })
            .collect()
    }

    fn review(&self, cfg: &Config, raw: &str, key: &hmac::Key) -> Result<Value> {
        let target = local(cfg).ok();
        let config = std::path::absolute(&cfg.path)?;
        let state = self.dir.parent().context("missing state directory")?;
        let shell = if target.is_some() && self.enabled == Some(true) {
            Some(format!(
                "export XT_CONFIG={}\nexport XT_STATE_DIR={}\n{}",
                command::quote(printable(&config)?),
                command::quote(printable(state)?),
                self.path_export()?
            ))
        } else {
            None
        };
        // Offer a read-only preview. Registration stays in an explicit
        // terminal command, outside the browser's onboarding permission.
        let service = if target.is_some()
            && self.exe.with_file_name("xtd").is_file()
            && matches!(env::consts::OS, "macos" | "linux")
        {
            Some(format!(
                "XT_CONFIG={} XT_STATE_DIR={} {} setup xtd --print",
                command::quote(printable(&config)?),
                command::quote(printable(state)?),
                command::quote(printable(&self.exe)?)
            ))
        } else {
            None
        };
        let eligible: Vec<_> =
            cfg.targets.iter().filter(|(name, t)| cfg.intercept.permits(name, t)).map(|(name, _)| name).collect();
        let mut result = json!({
            "version":1, "directory":self.dir, "config":printable(&config)?, "target":target,
            "tools":self.tools, "links":self.links, "overflow":super::policy::settings(cfg), "movement":eligible,"routes":Self::routes(cfg,&eligible), "path":self.resolution(),
            "enabled":self.enabled, "save_output":cfg.intercept.save_output, "actions":self.actions(cfg), "shell":shell, "service_preview":service
        });
        let mut mac = hmac::Context::with_key(key);
        mac.update(b"crosstown/shims/v1\0");
        mac.update(&serde_json::to_vec(&(&result, self.owner, self.generation))?);
        mac.update(raw.as_bytes());
        result["revision"] = crate::identity::hex(mac.sign().as_ref()).into();
        Ok(result)
    }
}

pub(crate) fn console(state: &State, key: &hmac::Key, change: Option<(Change, &str)>) -> Result<Value> {
    let _lock = state.try_lock("shims.lock")?.context("another shim change in progress")?;
    crate::onboard::with_config(change.is_some(), |cfg, raw| {
        let view = Layout::inspect(state, Some(cfg))?;
        let review = view.review(cfg, raw, key)?;
        let Some((change, expected)) = change else { return Ok(review) };
        let actual = review["revision"].as_str().context("missing review revision")?;
        ensure!(
            bool::from(actual.as_bytes().ct_eq(expected.as_bytes())) && view.actions(cfg).contains(&change.action),
            "stale shim review"
        );
        match change.action {
            Action::Install => view.install()?,
            Action::Enable => view.toggle(true)?,
            Action::Disable => view.toggle(false)?,
            Action::CaptureOn | Action::CaptureOff => {
                let (updated, next) = super::policy::capture(cfg, raw, change.action == Action::CaptureOn)?;
                let result = view.review(&updated, &next, key)?;
                super::policy::publish(cfg, raw, &next)?;
                return Ok(result);
            }
        }
        Layout::inspect(state, Some(cfg))?.review(cfg, raw, key)
    })
}

// A switch review authorises a preview only. Saving requires a second
// token over this session, original review and exact proposed configuration.
pub(crate) fn overflow(
    state: &State,
    key: &hmac::Key,
    policy: super::policy::Policy,
    expected: &str,
    apply: bool,
) -> Result<Value> {
    let _lock = state.try_lock("shims.lock")?.context("another shim change in progress")?;
    crate::onboard::with_config(apply, |cfg, raw| {
        let view = Layout::inspect(state, Some(cfg))?;
        let current = view.review(cfg, raw, key)?;
        let original = current["revision"].as_str().context("missing review revision")?;
        let (updated, next) = policy.prepare(cfg, raw)?;
        let mut mac = hmac::Context::with_key(key);
        mac.update(b"crosstown/overflow/v1\0");
        mac.update(original.as_bytes());
        mac.update(next.as_bytes());
        let signature = crate::identity::hex(mac.sign().as_ref());
        let required = if apply { signature.as_str() } else { original };
        ensure!(bool::from(required.as_bytes().ct_eq(expected.as_bytes())), "stale overflow review");
        let mut result = view.review(&updated, &next, key)?;
        if apply {
            super::policy::publish(cfg, raw, &next)?;
        } else {
            result["revision"] = signature.into();
        }
        Ok(result)
    })
}
