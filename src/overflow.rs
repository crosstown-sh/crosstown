//! Opt-in movement of intercepted commands to an owned worker.
use crate::{classify::Class, config::Config};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

pub fn writes_tree(args: &[OsString]) -> bool {
    args.iter().skip(1).filter_map(|v| v.to_str()).any(|v| {
        let v = v.to_ascii_lowercase();
        matches!(v.as_str(), "-u" | "fmt" | "--accept" | "--bless" | "-record" | "--record" | "--save" | "--watch")
            || ["--update", "-update", "--write", "--fix", "--snapshot-update", "--watch="]
                .iter()
                .any(|p| v.starts_with(p))
    }) || ["INSTA_UPDATE", "UPDATE_SNAPSHOTS", "UPDATE_GOLDENS", "BLESS", "JEST_UPDATE_SNAPSHOT"]
        .iter()
        .any(|k| std::env::var_os(k).is_some())
}

pub(crate) fn allows_class(cfg: &Config, class: Class) -> bool {
    cfg.intercept.moving
        && class != Class::Pass
        && (class != Class::Build || cfg.intercept.fetch.get("build").is_some_and(|p| !p.is_empty()))
}

pub fn candidates(cfg: &Config, root: &Path, class: Class, args: &[OsString]) -> Vec<String> {
    if !allows_class(cfg, class)
        || !crate::snapshot::marker(root)
        || !crate::merge::streams()
        || std::env::var_os("XT_NO_MOVE").is_some()
        || writes_tree(args)
        || args.iter().skip(1).any(|v| {
            v.to_str().is_none_or(|v| v.starts_with('/') || v.contains("=/") || v.split('/').any(|s| s == ".."))
        })
    {
        return vec![];
    }
    cfg.targets.iter().filter(|(name, t)| cfg.intercept.permits(name, t)).map(|(name, _)| name.clone()).collect()
}

// Only a single wildcard in the final component. Both ends enforce the
// allowlist independently. No archive paths are handed to an extractor.
pub fn valid_pattern(path: &str) -> bool {
    !path.contains(['\0', '\r', '\n', '\\', '?', '[', ']'])
        && path.split('/').all(|v| {
            !v.is_empty() && v != "." && v != ".." && !v.eq_ignore_ascii_case(".git") && !v.eq_ignore_ascii_case(".jj")
        })
        && path.split_once('*').is_none_or(|(_, tail)| !tail.contains(['*', '/']))
}

fn matches(pattern: &str, file: &str) -> bool {
    if let Some((a, b)) = pattern.split_once('*') {
        file.strip_prefix(a).and_then(|s| s.strip_suffix(b)).is_some_and(|s| !s.contains('/') && !s.starts_with('.'))
    } else {
        file == pattern
    }
}

pub(crate) fn safe_parent(root: &Path, rel: &Path, create: bool) -> Result<PathBuf> {
    ensure!(fs::symlink_metadata(root)?.is_dir(), "unsafe output root");
    let mut path = root.to_owned();
    for part in rel.components() {
        ensure!(matches!(part, std::path::Component::Normal(_)), "invalid output directory");
        path.push(part);
        if create && !path.try_exists()? {
            fs::create_dir(&path)?;
        }
        ensure!(fs::symlink_metadata(&path)?.is_dir(), "unsafe output directory");
    }
    Ok(path)
}

/// Called by xtd while it holds the original run's slot.
pub fn send_outputs(root: &Path, dir: &str, patterns: &[String]) -> Result<()> {
    ensure!(dir.is_empty() || valid_pattern(dir) && !dir.contains('*'), "invalid source directory");
    let cwd = safe_parent(root, Path::new(dir), false)?;
    let mut archive = zip::ZipWriter::new(tempfile::tempfile()?);
    let mut sent = std::collections::BTreeSet::new();
    for pattern in patterns {
        ensure!(valid_pattern(pattern), "invalid output pattern");
        let parent = Path::new(pattern).parent().context("no parent")?;
        let base = safe_parent(&cwd, parent, false)?;
        let mut found = false;
        for entry in fs::read_dir(base)? {
            let entry = entry?;
            let rel = parent.join(entry.file_name());
            let Some(name) = rel.to_str() else { continue };
            if !matches(pattern, name) {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                continue;
            }
            ensure!(kind.is_file() && valid_pattern(name) && !name.contains('*'), "unsafe output file");
            found = true;
            if !sent.insert(rel.clone()) {
                continue;
            }
            let mut file = fs::File::open(entry.path())?;
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored)
                .large_file(file.metadata()?.len() >= u32::MAX as u64)
                .unix_permissions(file.metadata()?.permissions().mode() & 0o777);
            archive.start_file(name, options)?;
            io::copy(&mut file, &mut archive)?;
        }
        ensure!(found, "missing declared output");
    }
    use std::io::Seek;
    let mut file = archive.finish()?;
    file.rewind()?;
    io::copy(&mut file, &mut io::stdout().lock())?;
    Ok(())
}

pub fn collect(mut source: Command, out: &Path, patterns: &[String]) -> Result<()> {
    let file = tempfile::tempfile()?;
    source.stderr(std::process::Stdio::null());
    let mut copy = Command::new("cat");
    copy.stdout(file.try_clone()?);
    crate::proc::pipeline(&mut source, &mut copy, Some(Instant::now() + Duration::from_secs(300)))
        .context("could not retrieve declared outputs")?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut staged = Vec::new();
    let mut found = vec![false; patterns.len()];
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_owned();
        ensure!(
            entry.is_file() && !entry.is_symlink() && valid_pattern(&name) && !name.contains('*'),
            "unsafe returned file"
        );
        let mut allowed = false;
        for (ok, pattern) in found.iter_mut().zip(patterns) {
            if matches(pattern, &name) {
                *ok = true;
                allowed = true;
            }
        }
        ensure!(allowed, "unexpected returned file");
        let rel = Path::new(&name);
        let parent = safe_parent(out, rel.parent().context("invalid filename")?, true)?;
        let dest = out.join(rel);
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            ensure!(meta.is_file(), "unsafe output destination");
        }
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        ensure!(io::copy(&mut entry, &mut tmp)? == entry.size(), "incomplete returned file");
        tmp.as_file().set_permissions(fs::Permissions::from_mode(entry.unix_mode().unwrap_or(0o600) & 0o777))?;
        staged.push((tmp, dest));
    }
    ensure!(found.iter().all(|v| *v), "missing returned file");
    for (file, dest) in staged {
        file.persist(dest)?;
    }
    Ok(())
}

#[test]
fn outputs_are_relative_and_name_only_the_intended_files() {
    for path in
        ["", "..", "/bin", "target/../outside", "dir/.GIT/config", "a/*/b", "x/**", "./path", "a\nb", "bad//file"]
    {
        assert!(!valid_pattern(path), "{path:?}");
    }
    assert!(valid_pattern("target/release/*"));
    assert!(matches("target/release/*", "target/release/app"));
    assert!(!matches("target/release/*", "target/release/subdir/app"));
    assert!(!matches("target/release/*", "target/release/.hidden"));
    assert!(!matches("target/app", "target/app.bak"));
}
