//! Let a user opt in for one terminal without replacing any installed tools.
use crate::model::{Action, Item, View};
use anyhow::{Context, Result, ensure};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn setup(xt: Option<&Path>) -> Option<String> {
    let xt = xt?;
    if !xt.is_absolute() || !xt.ends_with("Crosstown.app/Contents/MacOS/xt") {
        return None;
    }
    let dir = xt.parent()?.to_str()?;
    // PATH has no escape for a colon. Keep the clipboard to a single line
    // and quote the whole path, including any embedded apostrophe.
    if dir.contains(':') || dir.chars().any(char::is_control) {
        return None;
    }
    Some(format!("export PATH='{}':\"$PATH\"", dir.replace('\'', "'\\''")))
}

pub fn with_setup(mut view: View, xt: Option<&Path>) -> View {
    if setup(xt).is_some() {
        let index =
            view.items.iter().position(|i| matches!(i, Item::Link(_, Action::Refresh))).unwrap_or(view.items.len());
        view.items.insert(index, Item::Link("Copy Terminal setup for xt".into(), Action::CopyTerminalSetup));
    }
    view
}

pub fn copy(xt: Option<&Path>) -> Result<()> {
    let command = setup(xt).context("Crosstown app path unavailable")?;
    let mut child = Command::new("/usr/bin/pbcopy").env("LC_ALL", "en_US.UTF-8").stdin(Stdio::piped()).spawn()?;
    let write = child.stdin.take().context("clipboard unavailable")?.write_all(command.as_bytes());
    let status = child.wait()?;
    write?;
    ensure!(status.success(), "could not copy Terminal setup");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_is_one_quoted_command_for_this_shell() {
        let app = "/Test's $(echo example) Apps/Crosstown.app/Contents/MacOS/xt";
        let line = setup(Some(Path::new(app))).unwrap();
        assert!(!line.contains('\n'));
        let out = Command::new("/bin/sh")
            .env_clear()
            .env("PATH", "/bin")
            .args(["-c", &format!("{line}\nprintf '%s' \"$PATH\"")])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{}:/bin", app.trim_end_matches("/xt")));
    }

    #[test]
    fn setup_requires_a_local_app_and_a_valid_path_entry() {
        assert_eq!(setup(None), None);
        for path in [
            "/bin/xt",
            "Crosstown.app/Contents/MacOS/xt",
            "/x:y/Crosstown.app/Contents/MacOS/xt",
            "/x\ny/Crosstown.app/Contents/MacOS/xt",
        ] {
            assert_eq!(setup(Some(Path::new(path))), None);
        }
    }
}
