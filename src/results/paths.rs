//! Restrict traversal to the requested subtrees. Never follow a symlink
//! while opening a file, including intermediate components replaced during a run.
use anyhow::{Context, Result, bail, ensure};
use globset::{GlobBuilder, GlobMatcher};
use std::{
    collections::BTreeSet,
    ffi::CString,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
};

pub fn valid(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.contains(['\\', '[', ']', '{', '}'])
        && !path.contains(char::is_control)
        && path.split('/').count() <= 64
        && path
            .split('/')
            .all(|s| !matches!(s, "" | "." | "..") && !s.eq_ignore_ascii_case(".git") && !s.eq_ignore_ascii_case(".jj"))
}

pub fn literal(path: &str) -> bool {
    valid(path) && !path.contains(['*', '?'])
}

pub fn open(root: &Path, name: &str) -> Result<File> {
    ensure!(literal(name), "unsafe result path");
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(root)?;
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        let part = CString::new(part)?;
        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        if parts.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: the directory descriptor and terminated path are live.
        let fd = unsafe { libc::openat(file.as_raw_fd(), part.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: a successful openat returns a fresh, owned descriptor.
        file = unsafe { File::from_raw_fd(fd) };
    }
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    Ok(file)
}

enum Part {
    Recursive,
    Match { pattern: GlobMatcher, hidden: bool },
}

pub struct Pattern(Vec<Part>);
impl Pattern {
    pub fn new(path: &str) -> Result<Self> {
        ensure!(valid(path), "invalid file pattern {path:?}");
        let mut parts = vec![];
        let mut recursive = false;
        for s in path.split('/') {
            if s == "**" {
                ensure!(!recursive, "one recursive wildcard per pattern");
                recursive = true;
                parts.push(Part::Recursive);
            } else {
                ensure!(!s.contains("**"), "** must be a complete path component");
                parts.push(Part::Match {
                    pattern: GlobBuilder::new(s).literal_separator(true).build()?.compile_matcher(),
                    hidden: s.starts_with('.'),
                });
            }
        }
        Ok(Self(parts))
    }

    pub fn matches(&self, file: &str) -> bool {
        let mut parts = &self.0[..];
        let mut names = file.split('/').collect::<Vec<_>>();
        if let Some(i) = parts.iter().position(|v| matches!(v, Part::Recursive)) {
            if names.len() < parts.len() - 1 {
                return false;
            }
            let end = names.len() + 1 - parts.len() + i;
            if names[i..end].iter().any(|s| s.starts_with('.')) {
                return false;
            }
            names.drain(i..end);
        }
        let mut names = names.into_iter();
        while let Some((part, rest)) = parts.split_first() {
            if let Part::Match { pattern, hidden } = part {
                let Some(name) = names.next() else { return false };
                if (!hidden && name.starts_with('.')) || !pattern.is_match(name) {
                    return false;
                }
            }
            parts = rest;
        }
        names.next().is_none()
    }

    pub fn find(&self, root: &Path) -> Result<BTreeSet<String>> {
        self.collect(root, super::MAX_FILES, None)
    }

    pub(crate) fn collect(
        &self,
        root: &Path,
        limit: usize,
        deadline: Option<std::time::Instant>,
    ) -> Result<BTreeSet<String>> {
        let mut files = BTreeSet::new();
        walk(root, Path::new(""), &self.0, &mut files, &mut 0, limit, deadline)?;
        Ok(files)
    }
}

fn walk(
    root: &Path,
    dir: &Path,
    parts: &[Part],
    files: &mut BTreeSet<String>,
    visits: &mut usize,
    limit: usize,
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    let Some((part, rest)) = parts.split_first() else { return Ok(()) };
    ensure!(dir.components().count() < 64, "directory too deep");
    if matches!(part, Part::Recursive) && !rest.is_empty() {
        walk(root, dir, rest, files, visits, limit, deadline)?;
    }
    for item in fs::read_dir(root.join(dir))? {
        let item = item?;
        *visits += 1;
        if *visits % 256 == 1 && deadline.is_some() {
            crate::proc::check(deadline)?;
        }
        ensure!(*visits <= 250_000, "too many entries while expanding paths");
        let name = item.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".jj") {
            continue;
        }
        let next = match part {
            Part::Recursive if !name.starts_with('.') => parts,
            Part::Match { pattern, hidden } if (*hidden || !name.starts_with('.')) && pattern.is_match(name) => rest,
            _ => continue,
        };
        let rel: PathBuf = dir.join(name);
        let ty = item.file_type()?;
        if ty.is_dir() {
            if !next.is_empty() {
                walk(root, &rel, next, files, visits, limit, deadline)?;
            }
        } else if rest.is_empty() {
            let name = rel.to_str().context("invalid result name")?;
            ensure!(ty.is_file() && literal(name), "unsafe file {name:?}");
            files.insert(name.into());
            ensure!(files.len() <= limit, "too many matched files");
        } else if ty.is_symlink() && !matches!(part, Part::Recursive) {
            bail!("unsafe directory {}", rel.display());
        }
    }
    Ok(())
}

#[test]
fn globs_match_whole_components_and_exclude_hidden_directories() {
    let p = Pattern::new("reports/**/suite-*.xml").unwrap();
    for name in ["reports/suite-a.xml", "reports/lib/group/suite-1.xml"] {
        assert!(p.matches(name));
    }
    for name in ["suite-a.xml", "reports/.private/suite-a.xml", "reports/lib/other.xml", "reports/lib/suite-a.xml.bak"]
    {
        assert!(!p.matches(name));
    }
    for bad in ["../file", "dir//file", "**/**", "dir/.git/*", ".jj/repo/*", "dir/.JJ/*", "/file", "x**", "file\n"] {
        assert!(Pattern::new(bad).is_err());
    }
}
