//! Review automatic movement without probing a worker or changing the shim switch.
use super::{local, setup::Layout};
use crate::classify::Class;
use crate::{
    config::{Config, Intercept, TreePolicy},
    onboard,
};
use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs::File, path::Path};

#[derive(Args)]
pub struct Options {
    /// Complete list of allowed workers. Repeat for each destination.
    #[arg(short, long, value_name = "NAME", conflicts_with = "off")]
    target: Vec<String>,
    /// Keep intercepted commands here and clear the list
    #[arg(long)]
    off: bool,
    /// Wait when there is no timing history, e.g. 30s or 2m
    #[arg(long, requires = "target")]
    after: Option<String>,
    /// Write the policy to the configuration file
    #[arg(long)]
    apply: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    targets: Vec<String>,
    after: Option<String>,
}

pub(super) const CLASSES: [Class; 4] = [Class::Check, Class::Test, Class::Browser, Class::Build];

/// Only describe the caller-visible target. Do not include addresses,
/// requirements, environment keys or other workers in an agent response.
pub(crate) fn summary(cfg: &Config, name: &str) -> Option<Value> {
    let worker = cfg.targets.get(name)?;
    if !Intercept::eligible(worker) {
        return None;
    }
    let selected = cfg.intercept.permits(name, worker);
    let classes: Vec<_> = CLASSES
        .into_iter()
        .filter(|&class| {
            selected && crate::overflow::allows_class(cfg, class) && cfg.intercept.match_target(class, worker).is_ok()
        })
        .collect();
    Some(json!({"selected":selected, "classes":classes}))
}

pub(super) fn settings(cfg: &Config) -> Value {
    let policy = &cfg.intercept;
    let workers: Vec<_> = cfg
        .targets
        .iter()
        .filter(|(_, t)| Intercept::eligible(t))
        .map(|(name, t)| {
            json!({
                "name":name, "kind":t.kind.name(), "host":t.host.as_ref().or(t.peer_name.as_ref()),
                "directory":t.work_dir, "committed": t.tree == Some(TreePolicy::Committed),
                "custom_setup":t.setup.is_some() || !t.overlay.is_empty(),
                "custom_transport":t.ssh.is_some() || !t.ssh_options.is_empty(),
                "pass_env":t.pass_env, "tags":t.all_tags(),
                "selected":policy.permits(name,t)
            })
        })
        .collect();
    json!({
        "enabled":policy.moving,
        "automatic":policy.moving && policy.targets.is_none(),
        "after":policy.move_after.as_deref().unwrap_or("30s"),
        "workers":workers, "outputs":policy.fetch
    })
}

// Keep comments, custom keys and unrelated tables, including provider secrets,
// out of the response. Modify only the three policy keys in the original file.
impl Policy {
    pub(super) fn prepare(&self, cfg: &Config, raw: &str) -> Result<(Config, String)> {
        let enabled = !self.targets.is_empty();
        if enabled {
            local(cfg)?;
        } else {
            ensure!(self.after.is_none(), "select a worker to set the delay");
        }
        if let Some(delay) = &self.after {
            ensure!(delay.len() <= 32 && delay.trim() == delay, "use a delay such as 30s or 2m");
            crate::duration::parse(delay)?.checked_mul(1_000_000).context("delay too large")?;
        }
        let names: BTreeSet<_> = self.targets.iter().map(String::as_str).collect();
        ensure!(names.len() == self.targets.len(), "select each worker only once");
        for name in &names {
            ensure!(Intercept::eligible(cfg.target(name)?), "{name} cannot receive intercepted commands");
        }
        let mut changes = vec![("move", enabled.into()), ("targets", toml_edit::Array::from_iter(names).into())];
        if let Some(delay) = &self.after {
            changes.push(("move_after", delay.as_str().into()));
        }
        edit(cfg, raw, changes)
    }
}

fn edit(cfg: &Config, raw: &str, changes: Vec<(&str, toml_edit::Value)>) -> Result<(Config, String)> {
    ensure!(!raw.is_empty(), "configure a local target first");
    let mut doc = raw.parse::<toml_edit::DocumentMut>().map_err(|_| anyhow::anyhow!("cannot edit configuration"))?;
    let table = doc
        .entry("intercept")
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .context("expected an intercept table")?;
    for (key, mut value) in changes {
        if let Some(old) = table.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
            *value.decor_mut() = old.decor().clone();
            *old = value;
        } else {
            table.insert(key, toml_edit::Item::Value(value));
        }
    }
    let next = doc.to_string();
    let mut updated = Config::parse_for_console(&next, false).context("cannot use these interception settings")?;
    updated.path.clone_from(&cfg.path);
    Ok((updated, next))
}

pub(super) fn capture(cfg: &Config, raw: &str, enable: bool) -> Result<(Config, String)> {
    if enable {
        local(cfg)?;
    }
    edit(cfg, raw, vec![("save_output", enable.into())])
}

pub fn capture_cli(enable: bool, apply: bool, json: bool) -> Result<i32> {
    onboard::with_config(apply, |cfg, raw| {
        let previous = cfg.intercept.save_output;
        let (_, next) = capture(cfg, raw, enable)?;
        let written = apply && previous != enable;
        if written {
            publish(cfg, raw, &next)?;
        }
        if json {
            println!(
                "{}",
                json!({"version":1,"config":cfg.path,"written":written,"previous":previous,
                "save_output":enable,"preview":!apply})
            );
        } else {
            let stage = if !apply {
                "Preview"
            } else if written {
                "Saved"
            } else {
                "Unchanged"
            };
            println!(
                "{stage} · {} · {}",
                cfg.path.display(),
                if enable { "save piped output" } else { "output capture off" }
            );
            if enable {
                println!(
                    "Future intercepted commands with null stdin and piped stdout and stderr may save sensitive output in local run logs. Set XT_NO_LOG=1 to opt out for one command."
                );
            }
            println!(
                "This affects all shells using this configuration. The shim switch, running jobs and existing logs stay unchanged."
            );
            if !apply && previous != enable {
                println!("Repeat with --apply to save.");
            }
        }
        Ok(0)
    })
}

// The writer holds the configuration directory lock through with_config.
pub(super) fn publish(cfg: &Config, raw: &str, next: &str) -> Result<()> {
    let parent = cfg.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    onboard::persist(&cfg.path, &File::open(parent)?, Some(raw), next)
}

pub fn cli(args: Options) -> Result<i32> {
    let change = args.off || !args.target.is_empty();
    ensure!(change || !args.apply, "select workers with --target or disable movement with --off");
    onboard::with_config(args.apply, |current, raw| {
        let proposal =
            change.then(|| Policy { targets: args.target, after: args.after }.prepare(current, raw)).transpose()?;
        let cfg = proposal.as_ref().map_or(current, |pair| &pair.0);
        let eligible: Vec<_> =
            cfg.targets.iter().filter(|(n, t)| cfg.intercept.permits(n, t)).map(|(n, _)| n).collect();
        let routes = Layout::routes(cfg, &eligible);
        let policy = settings(cfg);
        if let Some((_, next)) = &proposal
            && args.apply
        {
            publish(cfg, raw, next)?;
        }
        if args.json {
            println!(
                "{}",
                json!({"version":1,"config":cfg.path,"written":args.apply,"preview":change && !args.apply,
                "target":local(cfg).ok(),"overflow":policy,"movement":eligible,"routes":routes})
            );
        } else {
            let stage = if args.apply {
                "Saved"
            } else if change {
                "Preview"
            } else {
                "Current"
            };
            println!(
                "{stage} · {} · {}",
                cfg.path.display(),
                if cfg.intercept.moving { "worker overflow on" } else { "local only" }
            );
            if cfg.intercept.moving {
                println!("Wait without history · {}", policy["after"].as_str().unwrap());
                if cfg.intercept.targets.is_none() {
                    println!("Includes eligible automatic workers, even future additions.");
                }
            }
            for w in policy["workers"].as_array().unwrap() {
                println!(
                    "{} {} · {} · {} · {}",
                    if w["selected"] == true { "[x]" } else { "[ ]" },
                    w["name"].as_str().unwrap(),
                    w["host"].as_str().unwrap_or("paired worker"),
                    w["directory"].as_str().unwrap_or("worker directory"),
                    if w["committed"] == true { "committed only" } else { "working tree" }
                );
                if w["custom_setup"] == true || w["custom_transport"] == true {
                    println!("  Check custom setup, overlays and transport in the config.");
                }
                if !w["pass_env"].as_array().unwrap().is_empty() {
                    println!("  Forwarded names · {}", w["pass_env"]);
                }
            }
            for route in routes {
                let names = route["targets"].as_array().unwrap().iter().filter_map(Value::as_str).collect::<Vec<_>>();
                let label = if names.is_empty() { "local only".to_owned() } else { names.join(", ") };
                println!("{} · {label}", route["class"].as_str().unwrap());
                for reason in route["refused"].as_array().unwrap().iter().filter_map(Value::as_str) {
                    println!("  {reason}");
                }
            }
            if !eligible.is_empty() {
                println!(
                    "Eligible commands may send source, untracked files and allowed environment variables to these workers."
                );
            }
            if change && !args.apply {
                println!("Repeat with --apply to save. The shim switch stays unchanged.");
            }
        }
        Ok(0)
    })
}
