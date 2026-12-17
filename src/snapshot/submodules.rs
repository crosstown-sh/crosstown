//! Materialise declared, locally available submodules as ordinary trees.
//! No submodule URL, clone, checkout, or recursive Git push is involved.
use super::{Options, Repo, Source};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    io::{Seek, Write},
    path::{Component, Path, PathBuf},
    process::Command,
};

const MAX_DEPTH: usize = 16;

impl Repo {
    fn gitlinks(staged: &[u8]) -> Result<BTreeMap<String, String>> {
        let mut links = BTreeMap::new();
        for record in staged.split(|&b| b == 0) {
            let Some(rest) = record.strip_prefix(b"160000 ") else { continue };
            let (entry, path) = std::str::from_utf8(rest)
                .context("submodule path must be UTF-8")?
                .split_once('\t')
                .context("invalid Git index entry")?;
            let oid = entry.strip_suffix(" 0").context("unresolved submodule conflict")?;
            links.insert(path.to_owned(), oid.to_owned());
        }
        Ok(links)
    }

    pub(crate) fn module_paths(&self) -> Result<Vec<String>> {
        if self.is_jj() || !self.root.join(".gitmodules").exists() {
            return Ok(Vec::new());
        }
        let staged = self.git_bytes(["ls-files", "--stage", "-z"], &[])?;
        Ok(Self::gitlinks(&staged)?.into_keys().collect())
    }

    pub(crate) fn submodule(&self, path: &str, depth: usize) -> Result<Repo> {
        ensure!(depth < MAX_DEPTH, "submodules nested too deeply");
        ensure!(
            Path::new(path).components().all(|c| matches!(c, Component::Normal(_))) && !path.is_empty(),
            "invalid submodule path"
        );
        let root = self.root.join(path);
        let marker = root.join(".git");
        ensure!(marker.exists(), "submodule {path} is not initialised. Check it out locally before sending this tree");
        ensure!(
            root.canonicalize()? == self.root.canonicalize()?.join(path) && !marker.is_symlink(),
            "refusing a redirected submodule checkout at {path}"
        );
        // A gitfile is expected to point at the superproject's own module
        // store. Old-style checkouts have a directory inside the module.
        if !marker.is_dir() {
            ensure!(marker.is_file(), "invalid submodule gitfile");
            let pointer = fs::read_to_string(&marker)?;
            let target = root
                .join(pointer.trim_end().strip_prefix("gitdir: ").context("invalid submodule gitfile")?)
                .canonicalize()?;
            let parent = PathBuf::from(self.git(["rev-parse", "--path-format=absolute", "--git-common-dir"], &[])?)
                .canonicalize()?;
            ensure!(target.starts_with(parent.join("modules")), "submodule {path} points outside the module store");
        }
        let mut child = Repo { root, rel: String::new(), head: None, deadline: self.deadline, jj: None, archive: None };
        let top = child.git(["rev-parse", "--show-toplevel"], &[])?;
        ensure!(Path::new(&top).canonicalize()? == child.root.canonicalize()?, "wrong repository for submodule {path}");
        child.head = Some(child.resolve("HEAD")?);
        Ok(child)
    }

    // Pass only a tree ID to pack-objects. Even the local parent repository
    // never needs to import the child's commits, parents, tags or refs.
    fn import_tree(&self, child: &Repo, tree: &str) -> Result<()> {
        if self.git(["cat-file", "-e", tree], &[]).is_ok() {
            return Ok(());
        }
        let mut revision = tempfile::tempfile()?;
        writeln!(revision, "{tree}")?;
        revision.rewind()?;
        let command = |repo: &Repo| {
            let mut git = Command::new("git");
            git.arg("-C").arg(repo.object_root()).env("GIT_NO_REPLACE_OBJECTS", "1").env("GIT_NO_LAZY_FETCH", "1");
            git
        };
        let mut pack = command(child);
        pack.args(["pack-objects", "--quiet", "--stdout", "--revs"]);
        let mut unpack = command(self);
        unpack.args(["unpack-objects", "-q"]);
        crate::proc::pipeline_from(&mut pack, revision.into(), &mut unpack, self.deadline)
    }

    pub(super) fn expand_submodules(
        &self,
        staged: &[u8],
        source: Source,
        opts: &Options,
        env: &[(&str, &OsStr)],
        depth: usize,
    ) -> Result<bool> {
        let links = Self::gitlinks(staged)?;
        let working = matches!(source, Source::WorkingTree { .. }) && !self.is_jj();
        if working && (!links.is_empty() || self.root.join(".gitmodules").exists()) {
            // git add -A also creates gitlinks for unrelated embedded repos,
            // and silently stages a missing checkout as a deletion.
            let original = Self::gitlinks(&self.git_bytes(["ls-files", "--stage", "-z"], &[])?)?;
            for path in original.keys() {
                ensure!(
                    links.contains_key(path) || opts.exclude.iter().any(|p| Path::new(path).starts_with(p)),
                    "missing submodule {path}. Restore its checkout or stage its removal"
                );
            }
            for path in links.keys() {
                ensure!(original.contains_key(path), "refusing to send untracked nested repository {path}");
            }
        }
        if links.is_empty() {
            return Ok(false);
        }
        ensure!(!opts.intercepted, "keeping a checkout with submodules local");
        for key in ["GIT_INDEX_FILE", "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"] {
            ensure!(std::env::var_os(key).is_none(), "cannot safely resolve submodules with {key} set");
        }
        let modules = self
            .git_bytes(
                ["config", "--no-includes", "-z", "--blob=:.gitmodules", "--get-regexp", r"^submodule\..*\.path$"],
                env,
            )
            .context("a nested repository needs a tracked .gitmodules declaration")?;
        let declared: BTreeSet<_> = std::str::from_utf8(&modules)?
            .split_terminator('\0')
            .filter_map(|record| record.split_once('\n').map(|(_, path)| path))
            .collect();
        let mut dirty = false;
        for (path, oid) in links {
            ensure!(declared.contains(path.as_str()), "undeclared submodule {path}");
            let child = self.submodule(&path, depth).with_context(|| format!("opening submodule {path}"))?;
            let child_source = if working { source } else { Source::Ref(&oid) };
            let child_opts = Options { refuse_secrets: true, ..Default::default() };
            let (tree, changed) = child
                .snapshot_tree(child_source, &child_opts, depth + 1)
                .with_context(|| format!("snapshotting submodule {path}"))?;
            dirty |= changed || (working && child.head.as_ref() != Some(&oid));
            self.import_tree(&child, &tree).with_context(|| format!("importing submodule {path}"))?;
            self.git(["--literal-pathspecs", "update-index", "--force-remove", "--", &path], env)?;
            self.git(["read-tree", &format!("--prefix={path}/"), &tree], env)?;
        }
        Ok(dirty)
    }
}
