#![cfg(unix)]
use anyhow::Result;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires cargo build --bins in the parent checkout and loopback"]
fn bundled_console_preview_and_parent_loss() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let bins = std::env::var_os("XT_TEST_BINS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/debug"));
    for exe in ["xt", "xtd"] {
        fs::copy(bins.join(exe), root.join(exe))?;
    }
    fs::copy(env!("CARGO_BIN_EXE_xt-tray"), root.join("xt-tray"))?;
    let launch = |name: &str| {
        let mut cmd = Command::new(root.join(name));
        cmd.current_dir(&root)
            .env_clear()
            .env("HOME", &root)
            .env("PATH", "/bin:/usr/bin")
            .env("XT_CONFIG", root.join("targets.toml"))
            .env("XT_STATE_DIR", root.join("state"));
        cmd
    };
    let check = |out: std::process::Output| {
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let menu = String::from_utf8(out.stdout).unwrap();
        assert!(!menu.contains("127.0.0.1"));
        menu
    };
    let menu = check(launch("xt-tray").args(["--demo", "--check"]).output()?);
    assert!(menu.contains("1 here · 1 elsewhere · 2 queued") && menu.contains("Memory"), "{menu}");
    assert!(!root.join("state").exists());
    let empty = check(launch("xt-tray").arg("--check").output()?);
    assert!(empty.contains("No targets configured") && empty.contains("Workspace setup"));
    assert!(empty.contains("Local queue at login") && !menu.contains("Local queue at login"));
    assert!(empty.contains("Link xt in ~/.local/bin") && !menu.contains("Terminal link"));
    assert!(!root.join(".local/bin/xt").is_symlink());
    check(launch("xt-tray").arg("--link-xt").output()?);
    let linked = check(launch("xt-tray").arg("--check").output()?);
    assert!(linked.contains("Remove this xt link"));
    let hello = check(launch(".local/bin/xt").arg("--version").output()?);
    assert!(hello.starts_with("xt "));
    check(launch("xt-tray").arg("--unlink-xt").output()?);
    assert!(!root.join(".local/bin/xt").is_symlink());
    assert!(!root.join("targets.toml").exists());
    assert!(!empty.contains("Check targets") && !menu.contains("Check targets"));
    fs::write(root.join("targets.toml"), "[targets.desk]\nkind='local'\nslots=1\n")?;
    let owned = check(launch("xt-tray").arg("--check").output()?);
    assert!(owned.contains("Check targets") && !owned.contains("End admin sessions"));
    let mut child = launch("xt")
        .args(["ui", "--demo", "--parent-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut link = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut link)?;
    let mut tray = launch("xt-tray")
        .args(["--connect", "--check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    tray.stdin.take().unwrap().write_all(link.as_bytes())?;
    assert_eq!(check(tray.wait_with_output()?), menu);
    assert!(child.try_wait()?.is_none());
    drop(child.stdin.take());
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(status) = child.try_wait()? {
            assert!(status.success());
            break;
        }
        if Instant::now() > end {
            child.kill()?;
            child.wait()?;
            panic!("owned console survived its parent pipe");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

#[test]
fn terminal_shortcut_is_explicit_user_only_and_never_adopts_a_different_command() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().canonicalize()?;
    let bin = home.join("My team's release $HOME");
    fs::create_dir(&bin)?;
    let tray = bin.join("xt-tray");
    fs::copy(env!("CARGO_BIN_EXE_xt-tray"), &tray)?;
    let start = |args: &[&str]| {
        let mut cmd = Command::new(&tray);
        cmd.args(args).current_dir(&home).env_clear().env("HOME", &home).env("PATH", "/usr/bin:/bin");
        cmd
    };
    let link = || start(&["--link-xt"]).output();
    let unlink = || start(&["--unlink-xt"]).output();
    let dest = home.join(".local/bin/xt");
    assert!(!link()?.status.success());
    for name in ["xt", "xtd"] {
        let path = bin.join(name);
        fs::write(&path, b"#!/bin/sh\necho test\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    }
    for extra in ["--check", "--demo", "--connect", "--smoke", "--unlink-xt"] {
        assert!(!start(&["--link-xt", extra]).output()?.status.success());
    }
    assert!(!start(&["--link-xt"]).env("XT_KEY", "agent").output()?.status.success());
    assert!(!start(&["--link-xt"]).env("HOME", "relative").output()?.status.success());
    assert!(unlink()?.status.success());
    assert!(!home.join(".local").exists());
    let private = home.join("elsewhere");
    fs::create_dir(&private)?;
    symlink(&private, home.join(".local"))?;
    assert!(!link()?.status.success());
    assert!(!private.join("bin").exists());
    fs::remove_file(home.join(".local"))?;
    assert!(link()?.status.success());
    assert!(link()?.status.success());
    assert_eq!(fs::read_link(&dest)?, bin.join("xt"));
    assert!(!home.join(".local/bin/xtd").exists());
    assert_eq!(Command::new(&dest).output()?.stdout, b"test\n");
    assert!(!start(&["--unlink-xt"]).env("XT_KEY", "agent").output()?.status.success());
    assert_eq!(fs::read_link(&dest)?, bin.join("xt"));
    assert!(unlink()?.status.success());
    assert!(!dest.is_symlink());
    fs::write(&dest, "existing xt")?;
    assert!(!link()?.status.success());
    assert!(!unlink()?.status.success());
    assert_eq!(fs::read_to_string(&dest)?, "existing xt");
    fs::remove_file(&dest)?;
    symlink("/no/such/other/xt", &dest)?;
    assert!(!link()?.status.success());
    assert!(!unlink()?.status.success());
    assert_eq!(fs::read_link(&dest)?, Path::new("/no/such/other/xt"));
    fs::remove_file(&dest)?;
    fs::set_permissions(dest.parent().unwrap(), fs::Permissions::from_mode(0o777))?;
    assert!(!link()?.status.success());
    assert!(!dest.is_symlink());
    assert!(!home.join(".zshrc").exists() && !home.join(".profile").exists());
    Ok(())
}
