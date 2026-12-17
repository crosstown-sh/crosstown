//! Snapshot commits: the tree to run, as a commit with no parent, made without
//! touching the caller's index, branches or stash.

mod files;
pub(crate) use files::FileSummary;
mod jujutsu;
mod lfs;
mod submodules;

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

use anyhow::{Context, Result, bail, ensure};

#[derive(Clone)]
pub struct Repo {
    jj: Option<jujutsu::Workspace>,
    archive: Option<std::sync::Arc<files::Archive>>,
    pub root: PathBuf,
    /// The caller's directory relative to the root ("" at the root).
    pub rel: String,
    pub head: Option<String>,
    pub deadline: Option<Instant>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    pub commit: String,
    pub dirty: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    /// The working tree with its changes; untracked files too when `untracked` is set.
    WorkingTree {
        untracked: bool,
    },
    Ref(&'a str),
}

#[derive(Default)]
pub struct Options {
    /// Paths left out of the snapshot.
    pub exclude: Vec<String>,
    /// Files from this machine added to it: path in the tree to local file.
    pub overlay: BTreeMap<String, PathBuf>,
    /// Refuse untracked files that look like secrets.
    pub refuse_secrets: bool,
    /// A shim can move only when the snapshot matches the caller's files.
    pub intercepted: bool,
}

fn git_bytes<I, S>(
    dir: &Path,
    deadline: Option<Instant>,
    args: I,
    envs: &[(&str, &OsStr)],
    input: Option<&[u8]>,
) -> Result<Vec<u8>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<_> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(&args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = crate::proc::output(&mut cmd, input, deadline, true).context("can't run git")?;
    if !out.status.success() {
        let what: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
        bail!("git {} failed: {}", what.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

pub(crate) fn marker(root: &Path) -> bool {
    root.join(".git").exists() || root.join(".jj").symlink_metadata().is_ok()
}

/// The repository around dir, if there is one.
pub fn find_repo(dir: &Path, deadline: Option<Instant>) -> Result<Option<Repo>> {
    // A nested checkout wins over its parent. Never fall back to an
    // enclosing Git repository on a jj error or missing executable.
    if let Some(root) = dir.ancestors().find(|path| marker(path))
        && root.join(".jj").symlink_metadata().is_ok()
    {
        return jujutsu::open(root, dir, deadline).map(Some);
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(["rev-parse", "--show-toplevel", "--show-prefix"]);
    let out = crate::proc::output(&mut cmd, None, deadline, true).context("can't run git")?;
    if !out.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let root = PathBuf::from(lines.next().unwrap_or_default());
    let rel = lines.next().unwrap_or_default().trim_end_matches('/').to_string();
    let mut repo = Repo { root, rel, head: None, deadline, jj: None, archive: None };
    repo.head = repo.git(["rev-parse", "--verify", "-q", "HEAD"], &[]).ok().filter(|s| !s.is_empty());
    crate::proc::check(deadline)?;
    Ok(Some(repo))
}

impl Repo {
    pub(crate) fn is_jj(&self) -> bool {
        self.jj.is_some()
    }

    /// Directory from which to transfer or inspect immutable Git objects.
    pub(crate) fn object_root(&self) -> &Path {
        self.jj.as_ref().map_or(&self.root, |jj| &jj.objects)
    }

    pub(crate) fn git<I, S>(&self, args: I, envs: &[(&str, &OsStr)]) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(String::from_utf8_lossy(&self.git_bytes(args, envs)?).trim_end().to_string())
    }

    fn git_bytes<I, S>(&self, args: I, envs: &[(&str, &OsStr)]) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.git_input(args, envs, None)
    }

    fn git_input<I, S>(&self, args: I, envs: &[(&str, &OsStr)], input: Option<&[u8]>) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        if let Some(jj) = &self.jj {
            let mut env = envs.to_vec();
            env.push(("GIT_WORK_TREE", self.root.as_os_str()));
            env.push(("GIT_DIR", jj.objects.as_os_str()));
            return git_bytes(&self.root, self.deadline, args, &env, input);
        }
        git_bytes(&self.root, self.deadline, args, envs, input)
    }

    pub fn resolve(&self, rev: &str) -> Result<String> {
        self.git(["rev-parse", "--verify", &format!("{rev}^{{commit}}")], &[])
            .with_context(|| format!("no commit {rev}"))
    }

    /// Changes to tracked files, or untracked files that aren't ignored.
    pub fn is_dirty(&self) -> Result<bool> {
        if self.archive.is_some() {
            return Ok(true);
        }
        if let Some(jj) = &self.jj {
            return Ok(jj.dirty);
        }
        self.git_dirty(0)
    }

    fn git_dirty(&self, depth: usize) -> Result<bool> {
        if !self
            .git(["status", "--porcelain", "--ignore-submodules=dirty", "--untracked-files=normal"], &[])?
            .is_empty()
        {
            return Ok(true);
        }
        // Git does not propagate --ignore-submodules=none into nested
        // status calls. A module's own ignore=all can hide deeper edits.
        for path in self.module_paths()? {
            if !self.root.join(&path).join(".git").exists() || self.submodule(&path, depth)?.git_dirty(depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn untracked(&self) -> Result<Vec<String>> {
        let out = if self.is_jj() {
            // jj tracks new paths at snapshot time. Apply the untracked-file
            // policy to additions relative to any parent, including a first commit.
            self.git(
                [
                    "diff-tree",
                    "--root",
                    "-m",
                    "-r",
                    "--no-commit-id",
                    "--no-renames",
                    "--diff-filter=A",
                    "--name-only",
                    "-z",
                    self.head.as_deref().context("no working-copy commit")?,
                    "--",
                ],
                &[],
            )?
        } else {
            self.git(["ls-files", "--others", "--exclude-standard", "-z"], &[])?
        };
        Ok(out.split('\0').filter(|s| !s.is_empty()).map(String::from).collect())
    }

    /// The blob id of a path in a commit, if it's there.
    pub fn blob(&self, commit: &str, path: &str) -> Option<String> {
        self.git(["rev-parse", "--verify", "-q", &format!("{commit}:{path}")], &[]).ok().filter(|s| !s.is_empty())
    }

    pub fn name(&self) -> String {
        if let Some(files) = &self.archive {
            return files.workspace.clone();
        }
        self.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "repo".into())
    }

    pub fn snapshot(&self, source: Source, opts: &Options) -> Result<Snapshot> {
        if let Some(files) = &self.archive
            && opts.overlay.is_empty()
        {
            return Ok(files.snapshot());
        }
        let (tree, dirty) = self.snapshot_tree(source, opts, 0)?;
        let commit = self.commit_snapshot(&tree)?;
        Ok(Snapshot { commit, dirty })
    }

    fn snapshot_tree(&self, source: Source, opts: &Options, depth: usize) -> Result<(String, bool)> {
        let tmp = tempfile::tempdir()?;
        let index = tmp.path().join("index");
        let env: [(&str, &OsStr); 1] = [("GIT_INDEX_FILE", index.as_os_str())];
        let mut dirty = match source {
            Source::Ref(rev) => {
                let commit = self.resolve(rev)?;
                self.git(["read-tree", &commit], &env)?;
                false
            }
            Source::WorkingTree { .. } if self.archive.is_some() => {
                let files = self.archive.as_ref().context("missing file archive")?;
                self.git(["read-tree", &files.commit], &env)?;
                true
            }
            Source::WorkingTree { untracked } if self.is_jj() => {
                let jj = self.jj.as_ref().context("missing Jujutsu workspace")?;
                ensure!(!jj.conflict, "Jujutsu working copy contains unresolved conflicts");
                ensure!(!jj.incomplete, "jj reported a warning, check jj status before sending this working copy");
                if opts.refuse_secrets || !untracked {
                    let new = self.untracked()?;
                    ensure!(untracked || new.is_empty(), "Jujutsu working copy adds untracked files");
                    ensure!(
                        !new.iter().any(|p| looks_secret(p)),
                        "untracked files that look like secrets won't leave this machine"
                    );
                }
                self.git(["read-tree", self.head.as_deref().context("no working-copy commit")?], &env)?;
                if opts.intercepted {
                    self.check_jj_checkout(&env)?;
                }
                jj.dirty
            }
            Source::WorkingTree { untracked } => {
                if opts.refuse_secrets || !untracked {
                    let new = self.untracked()?;
                    ensure!(untracked || new.is_empty(), "--dirty=tracked refuses untracked files");
                    let secrets: Vec<String> = new.into_iter().filter(|p| looks_secret(p)).collect();
                    if !secrets.is_empty() {
                        bail!(
                            "untracked files that look like secrets won't leave this machine: {}",
                            secrets.join(", ")
                        );
                    }
                }
                let real_index = PathBuf::from(self.git(["rev-parse", "--git-path", "index"], &[])?);
                let real_index = if real_index.is_absolute() { real_index } else { self.root.join(real_index) };
                if real_index.exists() {
                    std::fs::copy(&real_index, &index).context("can't copy the index")?;
                }
                // -u stages changes to tracked files only; -A adds untracked ones too.
                self.git(
                    [
                        "add",
                        if untracked { "-A" } else { "-u" },
                        "--",
                        ".",
                        ":(exclude,icase,glob)**/.jj",
                        ":(exclude,icase,glob)**/.jj/**",
                    ],
                    &env,
                )?;
                let tree = self.git(["write-tree"], &env)?;
                let head_tree = match &self.head {
                    Some(h) => self.git(["rev-parse", &format!("{h}^{{tree}}")], &[])?,
                    None => String::new(),
                };
                tree != head_tree
            }
        };
        if !opts.exclude.is_empty() {
            // -f: in a temporary index read from an older commit, a file may differ from both HEAD and the tree.
            let mut args = vec!["rm", "-r", "-q", "-f", "--cached", "--ignore-unmatch", "--"];
            args.extend(opts.exclude.iter().map(String::as_str));
            self.git(args, &env)?;
        }
        if self.archive.is_none() {
            let staged = self.git_bytes(["ls-files", "--stage", "-z"], &env)?;
            self.expand_lfs(&staged, &env, opts.intercepted)?;
            dirty |= self.expand_submodules(&staged, source, opts, &env, depth)?;
        }
        for (path, file) in &opts.overlay {
            let blob = self
                .git([OsStr::new("hash-object"), OsStr::new("-w"), file.as_os_str()], &[])
                .with_context(|| format!("overlay {path}"))?;
            let exec = std::fs::metadata(file)?.permissions().mode() & 0o111 != 0;
            let mode = if exec { "100755" } else { "100644" };
            self.git(["update-index", "--add", "--cacheinfo", &format!("{mode},{blob},{path}")], &env)?;
        }
        // A nested non-colocated workspace may have its entire repository
        // under .jj, including historical objects. Reject tracked metadata too.
        ensure!(
            self.git(["ls-files", "-z", "--", ":(glob,icase)**/.jj", ":(glob,icase)**/.jj/**"], &env)?.is_empty(),
            "snapshot contains .jj repository metadata"
        );
        Ok((self.git(["write-tree"], &env)?, dirty))
    }

    fn commit_snapshot(&self, tree: &str) -> Result<String> {
        let fixed: [(&str, &OsStr); 6] = [
            ("GIT_AUTHOR_NAME", OsStr::new("xt")),
            ("GIT_AUTHOR_EMAIL", OsStr::new("xt@localhost")),
            ("GIT_AUTHOR_DATE", OsStr::new("2000-01-01T00:00:00Z")),
            ("GIT_COMMITTER_NAME", OsStr::new("xt")),
            ("GIT_COMMITTER_EMAIL", OsStr::new("xt@localhost")),
            ("GIT_COMMITTER_DATE", OsStr::new("2000-01-01T00:00:00Z")),
        ];
        self.git(["commit-tree", tree, "-m", "xt snapshot"], &fixed)
    }
}

/// Environment variable names that look like they hold a secret.
pub fn looks_secret_name(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "PRIVATE"].iter().any(|w| n.contains(w))
        || n.ends_with("_KEY")
        || n == "KEY"
}

/// Untracked files that mustn't go to someone else's runners.
pub fn looks_secret(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    name.starts_with(".env")
        || name.starts_with("credentials")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ecdsa")
        || name.starts_with("id_ed25519")
        || [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore"].iter().any(|ext| name.ends_with(ext))
        || [".netrc", ".npmrc", ".pypirc", ".git-credentials"].contains(&name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names() {
        for p in [".env", "app/.env.local", "certs/site.pem", "x.key", "credentials.json", "id_ed25519", ".netrc"] {
            assert!(looks_secret(p), "{p}");
        }
        for p in ["src/main.rs", "environment.md", "keys.rs", "docs/key-rotation.md"] {
            assert!(!looks_secret(p), "{p}");
        }
        for n in ["GITHUB_TOKEN", "AWS_SECRET_ACCESS_KEY", "DB_PASSWORD", "API_KEY"] {
            assert!(looks_secret_name(n), "{n}");
        }
        for n in ["DATABASE_HOST", "KEYBOARD", "RUST_LOG"] {
            assert!(!looks_secret_name(n), "{n}");
        }
    }
}
