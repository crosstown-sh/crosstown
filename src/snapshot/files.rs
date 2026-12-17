//! A selected set of ordinary files, independent of any enclosing checkout.
//! Store one immutable archive for the queue and all shards. Git's existing
//! parentless pack transport also works on machines without a source remote.
use super::{Repo, Snapshot, find_repo, looks_secret};
use crate::{proc, results::paths};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::Arc,
    time::Instant,
};
use tempfile::TempDir;

const MAX_FILES: usize = 250_000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FileSummary {
    pub count: usize,
    pub bytes: u64,
}

pub(super) struct Archive {
    _directory: TempDir,
    pub workspace: String,
    pub commit: String,
    names: BTreeSet<String>,
    summary: FileSummary,
}

impl Archive {
    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot { commit: self.commit.clone(), dirty: true }
    }
}

fn select(dir: &Path, patterns: &[String], deadline: Option<Instant>) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for pattern in patterns {
        proc::check(deadline)?;
        let name = pattern.strip_prefix("./").unwrap_or(pattern);
        let name = name.strip_suffix('/').unwrap_or(name);
        let mut matched = if pattern.ends_with('/') {
            ensure!(paths::literal(name), "expected a directory name before the trailing slash");
            BTreeSet::new()
        } else {
            paths::Pattern::new(name)?.collect(dir, MAX_FILES, deadline)?
        };
        if matched.is_empty() && paths::literal(name) {
            matched = paths::Pattern::new(&format!("{name}/**"))?.collect(dir, MAX_FILES, deadline)?;
        }
        ensure!(!matched.is_empty(), "--files {pattern:?} matched no files");
        for path in matched {
            ensure!(
                !path.split('/').any(|p| looks_secret(p)
                    || matches!(p.to_ascii_lowercase().as_str(), ".aws" | ".ssh" | ".gnupg" | ".kube")),
                "refusing a secret-looking input {path:?}"
            );
            names.insert(path);
            ensure!(names.len() <= MAX_FILES, "too many input files");
        }
    }
    Ok(names)
}

// Open relative to the original directory without following links, including
// a path component swapped out between expansion and the read.
fn copy_input(dir: &Path, out: &Path, path: &str, deadline: Option<Instant>, buf: &mut [u8]) -> Result<(u64, bool)> {
    let mut file = paths::open(dir, path)?;
    let before = file.metadata()?;
    let exec = before.mode() & 0o111 != 0;
    let dest = out.join(path);
    fs::create_dir_all(dest.parent().context("missing input parent")?)?;
    let mut dst = OpenOptions::new().write(true).create_new(true).mode(if exec { 0o700 } else { 0o600 }).open(dest)?;
    let mut remaining = before.len();
    loop {
        proc::check(deadline)?;
        let n = file.read(buf)?;
        if n == 0 {
            break;
        }
        remaining = remaining.checked_sub(n as u64).context("input grew during copy")?;
        dst.write_all(&buf[..n])?;
    }
    let after = file.metadata()?;
    ensure!(
        remaining == 0
            && before.len() == after.len()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec(),
        "input changed during copy"
    );
    Ok((before.len(), exec))
}

impl Repo {
    pub(crate) fn for_run(dir: &Path, patterns: &[String], deadline: Option<Instant>) -> Result<Option<Self>> {
        if patterns.is_empty() {
            return find_repo(dir, deadline);
        }
        for key in [
            "GIT_INDEX_FILE",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ] {
            ensure!(std::env::var_os(key).is_none(), "unset {key} before using --files");
        }
        let names = select(dir, patterns, deadline).context("selecting --files inputs")?;
        let temp = tempfile::Builder::new().prefix("xt-input-").tempdir()?;
        let mut repo = Repo {
            root: temp.path().canonicalize()?,
            rel: String::new(),
            head: None,
            deadline,
            jj: None,
            archive: None,
        };
        repo.git(["init", "-q", "--template=", "-b", "main"], &[])?;
        let mut bytes = 0u64;
        let mut buf = vec![0; 128 * 1024];
        let mut index = Vec::new();
        let paths = names.iter().map(String::as_str).collect::<Vec<_>>();
        for chunk in paths.chunks(64) {
            let mut modes = Vec::new();
            for path in chunk {
                let (len, exec) = copy_input(dir, &repo.root, path, deadline, &mut buf)
                    .with_context(|| format!("copying input {path:?}"))?;
                bytes = bytes.checked_add(len).context("file input size overflow")?;
                modes.push(if exec { "100755" } else { "100644" });
            }
            // Never invoke a caller's clean filter or honour its ignore rules.
            let ids =
                repo.git(["hash-object", "-w", "--no-filters", "--"].into_iter().chain(chunk.iter().copied()), &[])?;
            ensure!(ids.lines().count() == chunk.len(), "missing input blob");
            for ((path, mode), oid) in chunk.iter().zip(modes).zip(ids.lines()) {
                write!(index, "{mode} {oid}\t{path}\0")?;
            }
        }
        repo.git_input(["-c", "core.hooksPath=/dev/null", "update-index", "-z", "--index-info"], &[], Some(&index))?;
        let tree = repo.git(["write-tree"], &[])?;
        let commit = repo.commit_snapshot(&tree)?;
        let workspace = format!("files-{}", dir.file_name().unwrap_or_default().to_string_lossy());
        repo.archive = Some(Arc::new(Archive {
            _directory: temp,
            workspace,
            commit,
            summary: FileSummary { count: names.len(), bytes },
            names,
        }));
        Ok(Some(repo))
    }

    pub(crate) fn file_summary(&self) -> Option<FileSummary> {
        self.archive.as_ref().map(|f| f.summary.clone())
    }

    pub(crate) fn file_snapshot(&self) -> Option<Snapshot> {
        self.archive.as_ref().map(|f| f.snapshot())
    }

    pub(crate) fn includes_ci_config(&self) -> bool {
        self.archive.as_ref().is_some_and(|f| {
            f.names.iter().any(|p| {
                let lower = p.to_ascii_lowercase();
                let path = Path::new(&lower);
                path.starts_with(".github/workflows") || path.starts_with(".circleci")
            })
        })
    }

    pub(crate) fn local_copy(&self) -> Result<Option<TempDir>> {
        let Some(files) = &self.archive else { return Ok(None) };
        let copy = tempfile::Builder::new().prefix("xt-files-").tempdir()?;
        let mut buf = vec![0; 128 * 1024];
        for path in &files.names {
            copy_input(&self.root, copy.path(), path, self.deadline, &mut buf)
                .with_context(|| format!("preparing local input {path:?}"))?;
        }
        Ok(Some(copy))
    }
}
