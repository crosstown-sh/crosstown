//! Use the working-copy commit from jj. Git HEAD can name its parent or
//! belong to a different workspace. Only the object store is shared.
use super::{Repo, git_bytes};
use anyhow::{Context, Result, ensure};
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

#[derive(Clone)]
pub(super) struct Workspace {
    pub objects: PathBuf,
    pub dirty: bool,
    pub conflict: bool,
    pub incomplete: bool,
}

struct Revision {
    id: String,
    dirty: bool,
    conflict: bool,
    incomplete: bool,
}

fn jj(root: &Path, deadline: Option<Instant>, refresh: bool, args: &[&str]) -> Result<(String, bool)> {
    // In colocated workspaces jj records additions in Git's index as
    // intent-to-add. Isolate that write even for the initial refresh.
    let temp = tempfile::tempdir()?;
    let mut cmd = Command::new("jj");
    cmd.env("GIT_INDEX_FILE", temp.path().join("index"));
    cmd.current_dir(root).args(["--no-pager", "--color", "never"]);
    if !refresh {
        cmd.arg("--ignore-working-copy");
    }
    cmd.args(args);
    let out = crate::proc::output_limited(&mut cmd, None, deadline, true, 128 * 1024)
        .context("cannot read Jujutsu workspace, check jj on PATH")?;
    ensure!(out.status.success(), "jj {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
    let text = String::from_utf8(out.stdout).context("non-UTF-8 jj response")?;
    let warning = !out.stderr.is_empty();
    Ok((text, warning))
}

fn revision(root: &Path, deadline: Option<Instant>, rev: &str, refresh: bool) -> Result<Revision> {
    const TEMPLATE: &str =
        r#"self.commit_id() ++ " " ++ self.empty() ++ " " ++ self.conflict() ++ " " ++ self.parents().len() ++ "\n""#;
    let (out, warning) =
        jj(root, deadline, refresh, &["log", "--no-graph", "--limit", "2", "-T", TEMPLATE, "-r", rev])?;
    let fields: Vec<_> = out.split_ascii_whitespace().collect();
    let [oid, empty, conflict, parents] = fields.as_slice() else {
        anyhow::bail!("Jujutsu revision must select exactly one commit");
    };
    ensure!(
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()) && !oid.bytes().all(|b| b == b'0'),
        "Jujutsu revision needs a real Git commit"
    );
    let empty = empty.parse::<bool>()?;
    let conflict = conflict.parse::<bool>()?;
    // Even an empty merge can introduce files from a second parent.
    let dirty = !empty || conflict || parents.parse::<usize>()? != 1 || warning;
    Ok(Revision { id: oid.to_string(), dirty, conflict, incomplete: warning })
}

pub(super) fn open(root: &Path, dir: &Path, deadline: Option<Instant>) -> Result<Repo> {
    let rel = dir.strip_prefix(root)?.to_str().context("non-UTF-8 workspace path")?.to_owned();
    ensure!(
        !rel.split('/').any(|p| p.eq_ignore_ascii_case(".jj") || p.eq_ignore_ascii_case(".git")),
        "cannot run inside repository metadata"
    );
    ensure!(root.join(".jj").symlink_metadata()?.is_dir(), "invalid Jujutsu workspace marker");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_OBJECT_DIRECTORY", "GIT_COMMON_DIR", "GIT_INDEX_FILE"] {
        ensure!(std::env::var_os(name).is_none(), "unset {name} before using a Jujutsu workspace");
    }
    let (reported, _) = jj(root, deadline, false, &["workspace", "root"])?;
    let reported = Path::new(reported.trim_end_matches(['\r', '\n']));
    ensure!(
        reported.is_absolute() && reported.canonicalize()? == root.canonicalize()?,
        "jj selected a different workspace"
    );
    let (path, _) = jj(root, deadline, false, &["git", "root"])?;
    let path = path.trim_end_matches(['\r', '\n']);
    ensure!(Path::new(path).is_absolute() && !path.contains(char::is_control), "invalid jj git root");
    let objects = PathBuf::from(path).canonicalize()?;
    ensure!(objects.is_dir() && objects.join("HEAD").is_file(), "missing Jujutsu Git store");
    let current = revision(root, deadline, "@", true)?;
    ensure!(
        git_bytes(&objects, deadline, ["cat-file", "-t", &current.id], &[], None)? == b"commit\n",
        "missing Jujutsu commit"
    );
    let jj = Workspace { objects, dirty: current.dirty, conflict: current.conflict, incomplete: current.incomplete };
    Ok(Repo { root: root.to_owned(), rel, head: Some(current.id), deadline, jj: Some(jj), archive: None })
}

impl Repo {
    /// Use jj's selector language only for a user's --ref. Snapshot IDs and
    /// --input point to parentless Git objects which jj does not track.
    pub(crate) fn selector(&self, rev: &str) -> Result<String> {
        if self.jj.is_none() {
            return self.resolve(rev);
        }
        let at = revision(&self.root, self.deadline, rev, false)?;
        ensure!(!at.conflict, "Jujutsu revision contains unresolved conflicts");
        ensure!(!at.incomplete, "jj reported a warning, check the selected revision with jj log");
        if self.head.as_ref() == Some(&at.id) {
            ensure!(
                !self.is_dirty()?,
                "Jujutsu @ has working changes. Omit --ref to run them or select a committed revision"
            );
        }
        self.resolve(&at.id)
    }

    /// A sparse checkout or a custom auto-track expression can make the
    /// on-disk files differ from @ even after a successful jj snapshot.
    pub(super) fn check_jj_checkout(&self, env: &[(&str, &std::ffi::OsStr)]) -> Result<()> {
        let id = self.head.as_deref().context("no working-copy commit")?;
        let changes = self.git(["diff", "--no-ext-diff", "--no-textconv", "--name-only", "-z", id, "--"], env)?;
        let extras = self.git(
            [
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                ".",
                ":(exclude,icase,glob)**/.jj",
                ":(exclude,icase,glob)**/.jj/**",
            ],
            env,
        )?;
        ensure!(changes.is_empty() && extras.is_empty(), "files differ from the Jujutsu working-copy commit");
        Ok(())
    }

    pub(crate) fn watch_commit(&self) -> Result<String> {
        let next = revision(&self.root, self.deadline, "@", true)?;
        ensure!(!next.incomplete, "jj could not snapshot the complete working copy, check jj status");
        Ok(next.id)
    }
}
