//! User-initiated terminal setup for a portable installation. Keep xtd
//! beside the real client so worker selection follows the same release.
use crate::model::{Action, Item, View};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env, fs,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, MetadataExt, symlink},
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq)]
enum Status {
    Free,
    Linked,
    Occupied,
}

fn status(dest: &Path, xt: &Path) -> Result<Status> {
    match fs::symlink_metadata(dest) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Status::Free),
        Err(e) => Err(e.into()),
        Ok(m) if m.is_symlink() && fs::read_link(dest)?.as_os_str() == xt.as_os_str() => Ok(Status::Linked),
        Ok(_) => Ok(Status::Occupied),
    }
}

fn destination(home: &Path, create: bool) -> Result<PathBuf> {
    ensure!(home.is_absolute() && home.parent().is_some(), "expected an absolute home directory");
    let mut dir = home.canonicalize()?;
    let owner = fs::metadata(&dir)?.uid();
    for name in [".local", "bin"] {
        dir.push(name);
        if create {
            match fs::DirBuilder::new().mode(0o755).create(&dir) {
                Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e.into()),
                _ => {}
            }
        }
        match fs::symlink_metadata(&dir) {
            Ok(m) => ensure!(
                m.is_dir() && m.uid() == owner && m.mode() & 0o022 == 0,
                "expected an owned directory without shared write access at {}",
                dir.display()
            ),
            Err(e) if !create && e.kind() == ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(home.join(".local/bin/xt"))
}

fn home() -> Result<PathBuf> {
    Ok(env::var_os("HOME").context("HOME is not set")?.into())
}

fn valid_pair(xt: &Path) -> bool {
    xt.is_absolute()
        && xt.file_name().is_some_and(|n| n == "xt")
        && !xt.components().any(|c| c.as_os_str() == "AppTranslocation")
        && [xt, &xt.with_file_name("xtd")].iter().all(|path| {
            fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0 && m.mode() & 0o022 == 0)
        })
}

fn change(home: &Path, xt: &Path, link: bool) -> Result<()> {
    ensure!(valid_pair(xt), "keep xt and xtd in a trusted, permanent installation");
    let dest = destination(home, link)?;
    match (link, status(&dest, xt)?) {
        // symlink fails atomically if a competing installer got here first.
        (true, Status::Free) => symlink(xt, dest)?,
        (false, Status::Linked) => fs::remove_file(dest)?,
        (_, Status::Occupied) => bail!("~/.local/bin/xt belongs to another installation. Left it untouched."),
        _ => {}
    }
    Ok(())
}

pub fn perform(xt: Option<&Path>, link: bool) -> Result<()> {
    change(&home()?, xt.context("requires a local installation")?, link)
}

pub fn render(mut view: View, xt: Option<&Path>) -> View {
    let Some(xt) = xt.filter(|xt| valid_pair(xt)) else { return view };
    let Ok(home) = home() else { return view };
    let state = destination(&home, false).and_then(|dest| status(&dest, xt));
    let mut items = match state {
        Ok(Status::Free) => vec![Item::Link("Link xt in ~/.local/bin".into(), Action::XtLink(true))],
        Ok(Status::Linked) => vec![
            Item::Info("~/.local/bin/xt links to this app".into()),
            Item::Link("Remove this xt link".into(), Action::XtLink(false)),
        ],
        Ok(Status::Occupied) => vec![Item::Info("~/.local/bin/xt already in use".into())],
        Err(_) => vec![Item::Info("Check ~/.local/bin permissions".into())],
    };
    if matches!(state, Ok(Status::Free | Status::Linked)) {
        items.push(Item::Info("Requires ~/.local/bin on PATH".into()));
    }
    let index = view.items.iter().position(|i| matches!(i, Item::Link(_, Action::Refresh))).unwrap_or(view.items.len());
    view.items.insert(index, Item::Group("Terminal link".into(), items));
    view
}
