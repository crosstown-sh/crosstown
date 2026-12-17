use super::git;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub fn module(parent: &Path, source: &Path, path: &str) -> PathBuf {
    fs::create_dir_all(source).unwrap();
    git(source, &["init", "-q", "-b", "main"]);
    fs::write(source.join("lib"), "historical\n").unwrap();
    git(source, &["add", "lib"]);
    git(source, &["commit", "-qm", "past"]);
    fs::write(source.join("lib"), "pinned\n").unwrap();
    fs::write(source.join(".gitignore"), "build/\n").unwrap();
    std::os::unix::fs::symlink("lib", source.join("link")).unwrap();
    git(source, &["add", "-A"]);
    git(source, &["update-index", "--chmod=+x", "lib"]);
    git(source, &["commit", "-qm", "pin"]);
    git(
        parent,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            "--name",
            "dep",
            source.to_str().unwrap(),
            path,
        ],
    );
    git(parent, &["commit", "-qm", "module"]);
    parent.join(path)
}
