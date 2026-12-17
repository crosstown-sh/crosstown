mod common;

use common::{World, git, text, wait_until};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const MODULE: &str = "vendor/shared kit";

use common::submodule::module;

fn setup(w: &World) -> PathBuf {
    module(&w.repo, &w.root.join("origin"), MODULE)
}

fn absent(repo: &Path, object: &str) {
    assert!(!Command::new("git").arg("-C").arg(repo).args(["cat-file", "-e", object]).status().unwrap().success());
}

#[test]
fn working_files_and_pinned_refs_are_separate_and_indexes_and_history_stay_private() {
    let w = World::new("");
    let child = setup(&w);
    let pin = git(&child, &["rev-parse", "HEAD"]);
    let old = git(&child, &["rev-parse", "HEAD~:lib"]);
    let script = "cd 'vendor/shared kit' && test ! -e .git && test -x lib && test -L link && test ! -e build && cat link && echo $XT_DIRTY";
    let out = w.run(&["run", "-t", "box", "--", script]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "pinned\n0\n");
    fs::write(child.join("lib"), "other commit\n").unwrap();
    git(&child, &["commit", "-qam", "moved"]);
    fs::write(child.join("lib"), "staged\n").unwrap();
    git(&child, &["add", "lib"]);
    fs::write(child.join("lib"), "working\n").unwrap();
    fs::write(child.join("new"), "new\n").unwrap();
    fs::create_dir(child.join("build")).unwrap();
    fs::write(child.join("build/out"), "private").unwrap();
    let indexes = [w.repo.join(".git/index"), w.repo.join(".git/modules/dep/index")];
    let before = indexes.each_ref().map(|p| fs::read(p).unwrap());
    let out = w.run(&["run", "-t", "box", "--", &format!("{script} && cat new")]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "working\n1\nnew\n");
    let out = w.run(&["run", "-t", "box", "--ref", "HEAD", "--", &format!("{script} && test ! -e new")]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "pinned\n0\n");
    assert_eq!(indexes.each_ref().map(|p| fs::read(p).unwrap()), before);
    for repo in [&w.repo, &w.src(1)] {
        absent(repo, &pin);
        absent(repo, &old);
    }
    assert_eq!(git(&child, &["show", ":lib"]), "staged");
}

#[test]
fn nested_submodules_follow_each_pin_and_apply_secrets_policy() {
    let w = World::new("");
    let child = setup(&w);
    let leaf = module(&child, &w.root.join("transitive"), "nested");
    git(&w.repo, &["commit", "-qam", "nested"]);
    fs::write(leaf.join("lib"), "edited\n").unwrap();
    let cmd = "cat 'vendor/shared kit/nested/lib'; echo $XT_DIRTY";
    let out = w.run(&["run", "-t", "box", "--", cmd]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "edited\n1\n");
    fs::write(leaf.join(".env"), "never upload").unwrap();
    let out = w.run(&["run", "-t", "box", "--", cmd]);
    let err = text(&out.stderr);
    assert!(
        !out.status.success() && err.contains("nested") && err.contains("secrets") && !err.contains("never upload"),
        "{err}"
    );
    let out = w.run(&["run", "-t", "box", "--ref", "HEAD", "--", cmd]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "pinned\n0\n");
}

#[test]
fn refuses_missing_or_redirected_checkout_without_initialising_it() {
    let w = World::new("");
    let child = setup(&w);
    let other = w.root.join("elsewhere");
    fs::rename(&child, &other).unwrap();
    for rev in [false, true] {
        let mut args = vec!["run", "-t", "box"];
        if rev {
            args.extend(["--ref", "HEAD"]);
        }
        args.extend(["--", "true"]);
        let out = w.run(&args);
        let err = text(&out.stderr);
        assert!(!out.status.success() && err.contains("submodule"), "{err}");
        assert!(!child.exists());
    }
    std::os::unix::fs::symlink(&other, &child).unwrap();
    let out = w.run(&["run", "-t", "box", "--ref", "HEAD", "--", "true"]);
    let err = text(&out.stderr);
    assert!(!out.status.success() && (err.contains("redirected") || err.contains("symbolic link")), "{err}");
    assert!(!w.src(1).exists());
}

#[test]
fn never_expands_an_untracked_embedded_repository() {
    let w = World::new("");
    git(&w.repo, &["clone", "-q", ".", "private"]);
    let out = w.run(&["run", "-t", "box", "--", "true"]);
    assert!(
        !out.status.success() && text(&out.stderr).contains("untracked nested repository"),
        "{}",
        text(&out.stderr)
    );
    assert!(!w.src(1).exists());
}

#[test]
fn watch_sees_consecutive_edits_even_with_ignore_all() {
    let w = World::new("");
    let child = setup(&w);
    let leaf = module(&child, &w.root.join("leaf"), "leaf");
    git(&w.repo, &["commit", "-qam", "nested"]);
    git(&child, &["config", "submodule.dep.ignore", "all"]);
    fs::write(leaf.join("lib"), "first\n").unwrap();
    let trace = w.root.join("events");
    let script = format!("cat 'vendor/shared kit/leaf/lib' >> '{}'", trace.display());
    let mut owner =
        w.xt(&["watch", "-t", "box", "--ttl", "50s", "--", &script]).stderr(Stdio::piped()).spawn().unwrap();
    let events = || fs::read_to_string(&trace).unwrap_or_default();
    wait_until("first run", || events() == "first\n" || owner.try_wait().unwrap().is_some());
    fs::write(leaf.join("lib"), "again\n").unwrap();
    wait_until("repeated edit", || events() == "first\nagain\n" || owner.try_wait().unwrap().is_some());
    if owner.try_wait().unwrap().is_none() {
        // SAFETY: our unreaped child.
        unsafe {
            libc::kill(owner.id() as i32, libc::SIGINT);
        }
    }
    let out = owner.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out.stderr));
    assert_eq!(events(), "first\nagain\n");
}
