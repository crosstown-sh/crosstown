//! The tray presents a release. The client authenticates it and owns the
//! installation lock, sequence checks and single-generation switch.
use crate::{
    api::hex,
    model::{Action, Item, View},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

enum Stage {
    Ready,
    Busy(thread::JoinHandle<Result<Value>>),
    Offer(String, String),
    Notice(&'static str),
}

pub(super) struct Channel {
    xt: PathBuf,
    root: PathBuf,
    pub(super) launcher: PathBuf,
    number: u64,
    stage: Stage,
}

fn invoke(xt: &Path, action: &str, root: Option<&Path>, expected: Option<&str>) -> Result<Value> {
    let mut command = Command::new(xt);
    command.args(["update", action]).env_clear().stdin(Stdio::null());
    if let Some(root) = root {
        command.arg("--root").arg(root);
    }
    if let Some(id) = expected {
        command.args(["--expected", id]);
    }
    let output = command.output()?;
    ensure!(output.status.success(), "desktop update command failed");
    Ok(serde_json::from_slice(&output.stdout)?)
}

impl Channel {
    pub(super) fn find(xt: &Path) -> Result<Option<Self>> {
        let Some(dir) = xt.ancestors().find(|d| {
            d.parent().is_some_and(|p| p.ends_with("releases"))
                && d.file_name().and_then(|v| v.to_str()).is_some_and(hex)
        }) else {
            return Ok(None);
        };
        let root = dir.parent().and_then(Path::parent).context("missing release root")?;
        if !root.join("install.json").try_exists()? {
            return Ok(None);
        }
        let info = invoke(xt, "location", None, None)?;
        let launcher = root.join("current").join(xt.strip_prefix(dir)?);
        ensure!(
            info["desktop"] == true
                && info["root"].as_str() == root.to_str()
                && info["bin"].as_str().map(Path::new) == launcher.parent(),
            "unexpected update location"
        );
        Ok(Some(Self {
            root: root.into(),
            xt: xt.into(),
            launcher,
            number: info["sequence"].as_u64().context("missing release number")?,
            stage: Stage::Ready,
        }))
    }

    fn current(&self) -> bool {
        self.launcher.canonicalize().is_ok_and(|p| p == self.xt)
    }

    pub(super) fn start(&mut self, expected: Option<String>) -> Result<()> {
        ensure!(self.current() && !matches!(self.stage, Stage::Busy(_)), "reopen the current application");
        if let Some(id) = &expected {
            ensure!(matches!(&self.stage,Stage::Offer(_,seen) if seen==id), "review the current update");
        }
        let xt = self.xt.clone();
        let root = self.root.clone();
        let action = if expected.is_some() { "apply" } else { "check" };
        self.stage = Stage::Busy(
            thread::Builder::new()
                .name("desktop-update".into())
                .spawn(move || invoke(&xt, action, Some(&root), expected.as_deref()))?,
        );
        Ok(())
    }

    fn done(info: Value) -> Stage {
        match info["outcome"].as_str() {
            Some("activated") => Stage::Notice("Installed · Quit and reopen Crosstown"),
            Some("current") => Stage::Notice("Up to date"),
            Some("deferred") => Stage::Notice("Waiting for staged rollout"),
            Some("available") if info["desktop"] == true => {
                if let (Some(version), Some(n), Some(id)) = (
                    info["seen"]["version"].as_str(),
                    info["seen"]["sequence"].as_u64(),
                    info["offer_id"].as_str().filter(|id| hex(id)),
                ) {
                    Stage::Offer(format!("Install {version} · Build {n}"), id.into())
                } else {
                    Stage::Notice("Check again before installing")
                }
            }
            _ => Stage::Notice("Update unconfirmed · Check again"),
        }
    }

    pub(super) fn render(&mut self, mut view: View) -> View {
        if matches!(&self.stage,Stage::Busy(job) if job.is_finished())
            && let Stage::Busy(job) = std::mem::replace(&mut self.stage, Stage::Ready)
        {
            self.stage = job
                .join()
                .ok()
                .and_then(Result::ok)
                .map(Self::done)
                .unwrap_or(Stage::Notice("Update unconfirmed · Check again"));
        }
        let mut items = vec![Item::Info(format!("Running build {}", self.number))];
        if self.current() {
            match &self.stage {
                Stage::Offer(label, id) => {
                    items.push(Item::Info("New launches use the update. Running jobs continue.".into()));
                    items.push(Item::Link(label.clone(), Action::Update(Some(id.clone()))));
                }
                Stage::Busy(_) => items.push(Item::Info("Verifying update…".into())),
                Stage::Notice(message) => items.push(Item::Info((*message).into())),
                Stage::Ready => {}
            }
            if !matches!(self.stage, Stage::Busy(_)) {
                items.push(Item::Link("Check for updates".into(), Action::Update(None)));
            }
        } else {
            items.push(Item::Info("Quit and reopen the app from current".into()));
        }
        let index =
            view.items.iter().position(|i| matches!(i, Item::Link(_, Action::Refresh))).unwrap_or(view.items.len());
        view.items.insert(index, Item::Group("Updates".into(), items));
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn install_needs_an_exact_desktop_offer() {
        let id = "a".repeat(64);
        let mut info = serde_json::json!({"desktop":true,"outcome":"available","seen":{"version":"1.2.3","sequence":4},"offer_id":id});
        assert!(matches!(Channel::done(info.clone()),Stage::Offer(_,v) if v==id));
        info["desktop"] = false.into();
        assert!(matches!(Channel::done(info.clone()), Stage::Notice(_)));
        info["desktop"] = true.into();
        info["outcome"] = "deferred".into();
        assert!(matches!(Channel::done(info.clone()), Stage::Notice(_)));
        info["outcome"] = "available".into();
        info["offer_id"] = "bad".into();
        assert!(matches!(Channel::done(info), Stage::Notice(_)));
    }
}
