use super::{World, text};
use std::{
    fs,
    process::{Command, Output},
};

pub fn setup(cmd: &mut Command, w: &World) {
    cmd.current_dir(&w.repo)
        .env("HOME", &w.root)
        .env("XDG_CONFIG_HOME", w.root.join("config"))
        .env("JJ_USER", "trial")
        .env("JJ_EMAIL", "trial@example.invalid")
        .env_remove("JJ_CONFIG")
        .env_remove("JJ_CONFIG_TOML")
        .env_remove("XT_KEY");
}
pub fn check(out: Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}
pub fn jj(w: &World, args: &[&str]) -> String {
    let mut cmd = Command::new("jj");
    setup(&mut cmd, w);
    check(cmd.args(args).output().unwrap()).trim().to_string()
}
pub fn init(w: &mut World, colocated: bool) {
    if colocated {
        jj(w, &["git", "init", "--colocate", "."]);
    } else {
        // A plain Git repository outside the jj workspace must never win.
        w.repo = w.repo.join("inner space");
        fs::create_dir(&w.repo).unwrap();
        jj(w, &["git", "init", "--no-colocate", "."]);
        fs::write(w.repo.join("a.txt"), "a1\n").unwrap();
        fs::create_dir(w.repo.join("sub")).unwrap();
        fs::write(w.repo.join("sub/s.txt"), "s1\n").unwrap();
        fs::write(w.repo.join(".gitignore"), "ignored.txt\n").unwrap();
        jj(w, &["commit", "-m", "one"]);
        assert!(!w.repo.join(".git").exists());
    }
}
