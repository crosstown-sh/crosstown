//! The catalogue is the only source of executable paths and arguments.
//! A request can select one of these entries by name, never supply one.
use super::{COMMANDS, Inventory, Probe, numeric};
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    path::Path,
    time::{Duration, Instant},
};

pub(crate) fn name(s: &str) -> bool {
    s.len() <= 32
        && s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        && !matches!(
            s,
            "xt" | "xtd"
                | "bin"
                | "simulators"
                | "nodejs"
                | "golang"
                | "dotnet-core"
                | "cap"
                | "runtime"
                | "trust"
                | "tool"
                | "project-tools"
                | "cpu"
                | "mem"
                | "disk"
        )
        && !COMMANDS.iter().any(|(key, bins, _)| s == *key || bins.contains(&s))
}

pub(super) fn argument(value: Option<&str>) -> Result<&str> {
    let arg = value.unwrap_or("--version");
    ensure!(matches!(arg, "--version" | "-version" | "version" | "-V"), "invalid tool version argument");
    Ok(arg)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Installed {
    pub tool: String,
    executable: String,
    version_arg: Option<String>,
}

pub(super) fn validate(entries: &[Installed]) -> Result<()> {
    ensure!(entries.len() <= 16, "too many installed tool probes");
    let mut seen = BTreeSet::new();
    for entry in entries {
        let path = Path::new(&entry.executable);
        ensure!(name(&entry.tool) && seen.insert(&entry.tool), "invalid or duplicate installed tool name");
        ensure!(
            path.is_absolute()
                && entry.executable.len() <= 4096
                && !entry.executable.contains(char::is_control)
                && path.file_name() == Some(entry.tool.as_ref()),
            "expected absolute installed tool path ending in the tool name"
        );
        argument(entry.version_arg.as_deref())?;
    }
    Ok(())
}

pub(super) fn observe(
    work: &Path,
    entries: &[Installed],
    inv: &mut Inventory,
    deadline: Option<Instant>,
) -> Result<()> {
    let mut selected =
        entries.iter().filter(|e| inv.requested.is_empty() || inv.requested.contains(&e.tool)).peekable();
    if selected.peek().is_none() {
        return Ok(());
    }
    let end = Instant::now() + Duration::from_secs(4);
    let probe = Probe::new(Some(work), Some(deadline.map_or(end, |d| d.min(end))))?;
    for entry in selected {
        let arg = argument(entry.version_arg.as_deref())?;
        let observed = probe.executable(&entry.tool).and_then(|first| {
            // Never run an unapproved binary earlier on PATH. Invoke the
            // owner's path even when a symlink on PATH points to it.
            let approved = Path::new(&entry.executable);
            if first.canonicalize().ok()? != approved.canonicalize().ok()? || approved.is_symlink() {
                return None;
            }
            let text = probe.output(approved, &[arg])?;
            super::super::version(&text).filter(|v| numeric(v))
        });
        if let Some(v) = observed {
            inv.tools.insert(entry.tool.clone(), v);
        } else {
            inv.unverified.push(entry.tool.clone());
        }
    }
    Ok(())
}
