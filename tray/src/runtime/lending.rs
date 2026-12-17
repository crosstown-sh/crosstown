//! Only a local menu click may ask systemd for worker control. Never poll
//! a privileged operation or derive a command from the workspace API.
use crate::model::{Action, Item, View};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const REVIEW: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Choice {
    Check,
    Pause,
    Resume,
}

#[derive(Default)]
pub struct Menu {
    checked: Option<(Instant, Value)>,
}

fn installed() -> bool {
    cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && Path::new("/etc/systemd/system/crosstown-worker.service").is_file()
        && Path::new("/usr/local/lib/crosstown/xtd").is_file()
}

impl Menu {
    fn status(&self) -> Option<&Value> {
        self.checked.as_ref().filter(|(at, _)| at.elapsed() < REVIEW).map(|(_, value)| value)
    }

    fn next(&self) -> Option<Choice> {
        let status = self.status()?;
        match status["lending"]["paused"].as_bool()? {
            false => Some(Choice::Pause),
            true if status["draining"] == false => Some(Choice::Resume),
            true => None,
        }
    }

    pub fn render(&self, view: View, local: bool) -> View {
        if local && installed() { self.insert(view) } else { view }
    }

    fn insert(&self, mut view: View) -> View {
        let mut items = Vec::new();
        if let Some(status) = self.status() {
            let lending = &status["lending"];
            if lending.is_null() {
                items.push(Item::Info("Lending is not configured".into()));
            } else {
                let state = if lending["paused"] == true { "Paused" } else { "Enabled" };
                items.push(Item::Info(format!("{state} · {}s grace", lending["yield_seconds"])));
                if status["draining"] == true {
                    items.push(Item::Info("Worker draining".into()));
                }
                if let Some(choice) = self.next() {
                    let title =
                        if choice == Choice::Pause { "Pause and reclaim lent VMs" } else { "Resume lending when idle" };
                    items.push(Item::Link(title.into(), Action::Lending(choice)));
                }
            }
        }
        items.push(Item::Link("Check lending status…".into(), Action::Lending(Choice::Check)));
        let i = view.items.iter().position(|i| matches!(i, Item::Link(_, Action::Refresh))).unwrap_or(view.items.len());
        view.items.insert(i, Item::Group("Lend this computer".into(), items));
        view
    }

    pub fn perform(&mut self, xt: Option<&Path>, choice: Choice) -> Result<()> {
        let xt = xt.context("lending requires a local workspace")?;
        ensure!(installed(), "installed Linux worker required");
        self.run(xt, choice)
    }

    fn run(&mut self, xt: &Path, choice: Choice) -> Result<()> {
        ensure!(choice == Choice::Check || Some(choice) == self.next(), "check lending status again");
        self.checked = None;
        let action = match choice {
            Choice::Check => "status",
            Choice::Pause => "pause-lending",
            Choice::Resume => "resume-lending",
        };
        let output =
            Command::new(xt).args(["setup", "xtd", "--worker", "--control", action]).stdin(Stdio::null()).output()?;
        ensure!(output.status.success(), "could not confirm worker control");
        let value: Value = serde_json::from_slice(&output.stdout)?;
        let lending = value.get("lending").context("missing worker lending state")?;
        ensure!(value["draining"].is_boolean(), "missing worker drain state");
        if !lending.is_null() || choice != Choice::Check {
            let paused = lending["paused"].as_bool().context("update the worker to manage lending")?;
            ensure!(lending["yield_seconds"].as_u64().is_some_and(|n| n > 0), "missing grace period");
            ensure!(choice == Choice::Check || paused == (choice == Choice::Pause), "worker change unconfirmed");
        }
        self.checked = Some((Instant::now(), value));
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn local_only_and_never_contact_the_service_for_a_menu_refresh() -> Result<()> {
        let mut menu = Menu::default();
        let view = View::disconnected();
        assert_eq!(menu.render(view.clone(), false), view);
        assert!(menu.perform(None, Choice::Check).is_err());
        let menu_view = menu.insert(view);
        assert!(matches!(menu_view.items.as_slice(), [_,Item::Group(_, links),Item::Link(_, Action::Refresh), ..]
            if matches!(links.as_slice(), [Item::Link(_, Action::Lending(Choice::Check))])));
        Ok(())
    }

    #[test]
    fn require_a_current_review_and_verify_the_result() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let xt = tmp.path().join("xt");
        fs::write(
            &xt,
            r#"#!/bin/sh
set -eu
test "$1 $2 $3 $4" = "setup xtd --worker --control"
test "$#" = 5
case "$5" in
  status|resume-lending) paused=false ;;
  pause-lending) paused=true ;;
  *) exit 1 ;;
esac
printf '{"draining":false,"lending":{"paused":%s,"yield_seconds":60}}\n' "$paused"
"#,
        )?;
        fs::set_permissions(&xt, fs::Permissions::from_mode(0o700))?;
        let mut menu = Menu::default();
        assert!(menu.run(&xt, Choice::Pause).is_err());
        menu.run(&xt, Choice::Check)?;
        assert_eq!(menu.next(), Some(Choice::Pause));
        menu.run(&xt, Choice::Pause)?;
        assert_eq!(menu.next(), Some(Choice::Resume));
        assert!(menu.run(&xt, Choice::Pause).is_err());
        menu.checked.as_mut().unwrap().1["draining"] = true.into();
        assert!(menu.run(&xt, Choice::Resume).is_err());
        menu.checked.as_mut().unwrap().1["draining"] = false.into();
        menu.run(&xt, Choice::Resume)?;
        menu.checked.as_mut().unwrap().0 -= REVIEW;
        assert!(menu.run(&xt, Choice::Pause).is_err());
        menu.run(&xt, Choice::Check)?;
        for response in [
            r#"{"draining":false,"lending":{"paused":false,"yield_seconds":60}}"#,
            r#"{"draining":false,"lending":{"yield_seconds":60}}"#,
            r#"{"draining":false,"lending":null}"#,
        ] {
            fs::write(&xt, format!("#!/bin/sh\necho '{response}'\n"))?;
            let result = menu.run(&xt, Choice::Pause);
            assert!(result.is_err());
            assert_eq!(menu.next(), None);
            menu.checked = Some((Instant::now(), serde_json::json!({"draining":false,"lending":{"paused":false}})));
        }
        Ok(())
    }
}
