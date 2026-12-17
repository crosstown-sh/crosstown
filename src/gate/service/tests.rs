use super::*;
use std::os::unix::fs::symlink;

#[test]
fn definitions_keep_arguments_separate_and_only_export_the_two_paths() -> Result<()> {
    let make = |manager| {
        Plan::new(
            manager,
            Path::new("/home/me"),
            Path::new("/apps/$tool 100%/xtd"),
            Path::new("/home/me/a&b"),
            Path::new("/a<>/foo \"bar\"%x$z"),
        )
    };
    let mac = make(Manager::Launchd)?;
    assert!(mac.body.contains("<string>/apps/$tool 100%/xtd</string>"));
    assert!(mac.body.contains("/a&lt;&gt;/foo \"bar\"%x$z"));
    assert!(mac.body.contains("/home/me/a&amp;b"));
    let linux = make(Manager::Systemd)?;
    assert!(linux.body.contains(r#"ExecStart="/apps/$$tool 100%%/xtd" serve --persistent"#));
    assert!(linux.body.contains(r#""XT_CONFIG=/a<>/foo \"bar\"%%x$z" "XT_STATE_DIR=/home/me/a&b""#));
    for plan in [mac, linux] {
        assert!(plan.body.contains("--persistent"));
        for forbidden in ["XT_KEY", "peer", "--listen", "--allow-agents", "/bin/sh"] {
            assert!(!plan.body.contains(forbidden));
        }
    }
    assert!(path_text(Path::new("/tmp/foo\nbar")).is_err());
    assert!(path_text(Path::new("relative")).is_err());
    Ok(())
}

#[test]
fn launch_and_removal_use_only_the_users_specific_registration() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    for manager in [Manager::Launchd, Manager::Systemd] {
        let plan = Plan::new(manager, path, &path.join("xtd"), path, &path.join("config"))?;
        for (uninstall, loaded) in [(false, false), (false, true), (true, true), (true, false)] {
            let mut calls = vec![];
            plan.request(uninstall, |exe, args| {
                let success = args[0] != "print" || loaded || !args[1].contains(&plan.name);
                calls.push((exe.to_string(), args.iter().map(|a| a.to_string()).collect::<Vec<_>>()));
                Ok(success)
            })?;
            let (exe, args) = calls.last().unwrap();
            match manager {
                Manager::Systemd => {
                    assert_eq!(calls.len(), 1);
                    assert_eq!(exe, "/usr/bin/systemctl");
                    assert_eq!(
                        args,
                        &[
                            "--user",
                            if uninstall { "disable" } else { "enable" },
                            "--now",
                            plan.file.file_name().unwrap().to_str().unwrap()
                        ]
                    );
                }
                Manager::Launchd => {
                    assert_eq!(calls.len(), 2);
                    assert_eq!(exe, "/bin/launchctl");
                    assert_eq!(
                        args[0],
                        match (uninstall, loaded) {
                            (true, true) => "bootout",
                            (true, false) => "print",
                            (false, true) => "kickstart",
                            (false, false) => "bootstrap",
                        }
                    );
                    assert!(args[1].starts_with("gui/"));
                    if args[0] == "bootout" || args[0] == "bootstrap" {
                        assert_eq!(Path::new(&args[2]), plan.file);
                    }
                }
            }
        }
        assert!(plan.request(false, |_, _| Ok(false)).is_err());
    }
    Ok(())
}

#[test]
fn failed_manager_leaves_recoverable_exact_definition_and_never_removes_an_edit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("state");
    let before = absolute(&root)?;
    let state = State::at(root.clone())?;
    assert_eq!(before, root.canonicalize()?);
    let plan =
        Plan::new(Manager::Launchd, &temp.path().join("agents"), &root.join("xtd"), &root, &root.join("config"))?;
    let lock = state.lock("daemon.lock")?;
    assert!(plan.apply(&state, false, |_| panic!()).is_err());
    assert!(!plan.file.exists());
    drop(lock);
    let err = plan
        .apply(&state, false, |remove| {
            assert!(!remove);
            bail!("activation failed")
        })
        .unwrap_err();
    assert!(err.to_string().contains("activation failed"));
    assert!(plan.installed()?);
    assert!(plan.write().is_err());
    assert!(plan.apply(&state, true, |_| bail!("not confirmed")).is_err());
    assert!(plan.installed()?);
    fs::write(&plan.file, "changed")?;
    for remove in [true, false] {
        assert!(plan.apply(&state, remove, |_| panic!()).is_err());
    }
    assert_eq!(fs::read_to_string(&plan.file)?, "changed");
    fs::remove_file(&plan.file)?;
    let other = root.join("unrelated");
    fs::write(&other, &plan.body)?;
    symlink(&other, &plan.file)?;
    assert!(plan.apply(&state, true, |_| panic!()).is_err());
    assert!(other.exists());
    fs::remove_file(&plan.file)?;
    plan.write()?;
    plan.apply(&state, true, |remove| {
        assert!(remove);
        Ok(())
    })?;
    plan.apply(&state, true, |_| panic!())?;
    assert!(!plan.file.exists() && other.exists());
    Ok(())
}

// Launch only the disposable child. Neither service manager is invoked.
#[test]
#[ignore = "requires an isolated release xtd"]
fn standalone_login_service() -> Result<()> {
    use std::process::Stdio;
    let exe = Path::new("target/standalone-check/release/xtd").canonicalize()?;
    let temp = tempfile::tempdir()?;
    let state = State::at(temp.path().join("state"))?;
    let config = temp.path().join("targets.toml");
    fs::write(&config, "[targets.here]\nkind='local'\nslots=1\n")?;
    let plan = Plan::new(Manager::Launchd, &temp.path().join("services"), &exe, &state.root, &config.canonicalize()?)?;
    struct Service(std::process::Child);
    impl Drop for Service {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut child = None;
    let start = plan.apply(&state, false, |remove| {
        assert!(!remove && plan.installed()?);
        child = Some(Service(
            Command::new(exe)
                .args(["serve", "--persistent"])
                .env_clear()
                .env("XT_CONFIG", &config)
                .env("XT_STATE_DIR", &state.root)
                .stdin(Stdio::null())
                .spawn()?,
        ));
        Ok(())
    });
    start?;
    let child = &mut child.as_mut().unwrap().0;
    assert_eq!(plan.status(&state)?, Some(child.id()));
    plan.apply(&state, false, |_| panic!("duplicate startup"))?;
    let busy = available(&endpoint(&state)?, &state)?.unwrap();
    assert!(plan.apply(&state, true, |_| panic!("busy service must stay installed")).is_err());
    assert!(plan.installed()? && child.try_wait()?.is_none());
    drop(busy);
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        match plan.apply(&state, true, |remove| {
            assert!(remove);
            Ok(())
        }) {
            Ok(()) => break,
            Err(e) if e.to_string().contains("clients") && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(30))
            }
            Err(e) => return Err(e),
        }
    }
    assert!(child.wait()?.success());
    assert!(!plan.file.exists() && config.exists());
    Ok(())
}
