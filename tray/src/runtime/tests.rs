use super::*;
use crate::api::ADMIN_IDLE;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};

// A stand-in for a console process. It ends when its parent closes stdin.
fn console() -> Console {
    Console::owning(Command::new("/bin/cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap())
}

#[test]
fn admin_sessions_end_only_when_their_console_exits() -> Result<()> {
    let mut ws = Workspace::connected(console());
    // A session in use has no age limit. Only its own idle deadline ends it.
    ws.sessions.insert(Scope::Setup, console());
    ws.sessions.insert(Scope::Connections, console());
    // The console ended itself after its idle deadline.
    let idle = Console::owning(Command::new("/usr/bin/true").stdin(Stdio::piped()).spawn()?);
    let until = Instant::now() + Duration::from_secs(5);
    while idle.running().is_ok() && Instant::now() < until {
        thread::sleep(Duration::from_millis(20));
    }
    ws.sessions.insert(Scope::Probes, idle);
    ws.expire();
    assert_eq!(ws.sessions.keys().copied().collect::<Vec<_>>(), [Scope::Setup, Scope::Connections]);
    assert!(ws.main.running().is_ok());
    ws.perform(Action::EndAccess)?;
    assert!(ws.sessions.is_empty());
    Ok(())
}

#[test]
fn admin_consoles_get_the_idle_limit_and_the_workspace_does_not() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let xt = root.join("xt");
    let log = root.join("arguments");
    let quoted = format!("'{}'", log.to_str().unwrap().replace('\'', "'\\''"));
    fs::write(&xt, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" >> {quoted}\necho >> {quoted}\n"))?;
    fs::set_permissions(&xt, fs::Permissions::from_mode(0o700))?;
    // The stand-in prints no link, so each start fails after recording its flags.
    for scope in [Scope::Read, Scope::Setup, Scope::Approvals] {
        assert!(Console::start(&xt, scope).is_err());
    }
    let runs = fs::read_to_string(&log)?;
    let runs: Vec<Vec<&str>> = runs.split("\n\n").filter(|s| !s.is_empty()).map(|s| s.lines().collect()).collect();
    let limit = format!("--idle-timeout={}", ADMIN_IDLE.as_secs());
    assert_eq!(runs[0], ["ui", "--parent-stdin"]);
    assert_eq!(runs[1], ["ui", "--parent-stdin", "--onboard", &limit]);
    assert_eq!(runs[2], ["ui", "--parent-stdin", "--approvals", &limit]);
    Ok(())
}

#[test]
#[ignore = "requires cargo build --bins in the parent checkout and loopback"]
fn permissions_switch_staleness_and_expiry() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let config = root.join("targets.toml");
    let text = "[targets.here]\nkind='local'\nslots=2\n";
    fs::write(&config, text)?;
    let bins = std::env::var_os("XT_TEST_BINS")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/debug"));
    let real = bins.join("xt").canonicalize()?;
    let wrapper = root.join("xt");
    let quote = |p: &Path| format!("'{}'", p.to_str().unwrap().replace('\'', "'\\''"));
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncd {} || exit 1\nexec /usr/bin/env -i PATH=/bin:/usr/bin HOME=\"$PWD\" XT_CONFIG=\"$PWD/targets.toml\" XT_STATE_DIR=\"$PWD/state\" {} \"$@\"\n",
            quote(&root),
            quote(&real)
        ),
    )?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700))?;
    let install = Command::new(&wrapper).args(["setup", "shims"]).output()?;
    assert!(install.status.success(), "{}", String::from_utf8_lossy(&install.stderr));
    let mut ws = Workspace::owned(wrapper, false)?;
    assert!(ws.main.shims().is_err());
    assert!(ws.perform(Action::Review("demo-4".into())).is_err());
    assert!(ws.sessions.is_empty());
    let approvals = ws.access(Scope::Approvals)?;
    assert!(approvals.shims().is_err());
    let snapshot = approvals.snapshot()?;
    assert_eq!(snapshot["approvals"], true);
    assert_eq!(snapshot["expiry"]["idle_seconds"], ADMIN_IDLE.as_secs());
    // The menu sets no hard limit, only the idle one.
    assert!(snapshot["expiry"]["deadline"].is_null());
    assert!(ws.main.snapshot()?["expiry"].is_null());
    let checks = ws.access(Scope::Probes)?;
    assert!(checks.shims().is_err());
    let snapshot = checks.snapshot()?;
    assert_eq!(snapshot["probes"], true);
    assert!(snapshot["targets"][0]["probe"]["revision"].is_string());
    assert_eq!(snapshot["approvals"], false);
    assert_eq!(ws.main.snapshot()?["probes"], false);
    assert_eq!(ws.main.snapshot()?["login_queue"], false);
    assert_eq!(ws.access(Scope::Setup)?.snapshot()?["login_queue"], false);
    let login = ws.access(Scope::LoginQueue)?;
    assert!(login.shims().is_err());
    let grant = login.snapshot()?;
    assert_eq!(grant["login_queue"], true);
    for key in ["onboard", "pairing", "controls", "approvals", "probes", "submit"] {
        assert_eq!(grant[key], false);
    }
    let state = ws.access(Scope::Setup)?.shims().context("read shim settings")?;
    assert_eq!(state["enabled"], true);
    let switch = |s: &serde_json::Value| Action::Switch {
        enable: s["enabled"] == false,
        revision: s["revision"].as_str().unwrap().into(),
    };
    let stale = switch(&state);
    fs::write(&config, format!("{text}# edited by another session\n"))?;
    assert!(ws.perform(stale).is_err());
    let next = ws.access(Scope::Setup)?.shims().context("read shim settings")?;
    assert_eq!(next["enabled"], true);
    ws.perform(switch(&next))?;
    let next = ws.access(Scope::Setup)?.shims().context("read shim settings")?;
    assert_eq!(next["enabled"], false);
    ws.perform(switch(&next))?;
    let final_state = ws.access(Scope::Setup)?.shims().context("read shim settings")?;
    assert_eq!(final_state["enabled"], true);
    ws.sessions[&Scope::Setup].stop();
    assert!(ws.perform(switch(&final_state)).is_err());
    assert!(!ws.sessions.contains_key(&Scope::Setup));
    assert!(ws.sessions.contains_key(&Scope::Probes));
    ws.sessions[&Scope::Probes].stop();
    ws.expire();
    assert!(!ws.sessions.contains_key(&Scope::Probes));
    assert!(ws.sessions.contains_key(&Scope::Approvals));
    ws.perform(Action::EndAccess)?;
    assert!(ws.sessions.is_empty());
    assert_eq!(ws.main.snapshot()?["onboard"], false);
    Ok(())
}
