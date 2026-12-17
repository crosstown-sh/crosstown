mod discovery_trial;
mod relay_trial;
use super::*;
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn worker(p: &mut Pair, exe: PathBuf, keys: Vec<String>) -> Result<PathBuf> {
    let dir = p._root.path().canonicalize()?.join("worker");
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    fs::write(
        dir.join("queue.toml"),
        format!("slots=2\n[trust]\nstate_dir={:?}\ntarget='here'\nallow_agents=true\n", p.server.state.root),
    )?;
    p.server.offered = None;
    p.server.worker = Some(direct::Worker::open(&p.server.state, dir.clone(), keys, exe)?);
    Ok(dir)
}

#[test]
fn direct_config_requires_private_signed_worker_and_no_ssh_fallback() -> Result<()> {
    let device = key::public(&key::ephemeral()?);
    let sample = format!(
        "[targets.lab]\nkind='xtd'\nslots=2\nhost='[::1]:2345'\nwork_dir='/work'\nworker_device='{device}'\nworker_queue=true\n"
    );
    let cfg = Config::parse(&sample)?;
    let t = cfg.target("lab")?;
    assert_eq!(t.peer_name.as_deref(), Some("lab"));
    let caps = t.connector().capabilities(t);
    assert!(caps.has("shared_sessions") && caps.has("ssh_endpoint"));
    assert!(caps.has("direct") && caps.has("signed_worker") && caps.has("sessions") && caps.has("ports"));
    let relayed = Config::parse(&sample.replace("[::1]:2345", "relay://[::1]:2345"))?;
    let t = relayed.target("lab")?;
    let caps = t.connector().capabilities(t);
    assert!(caps.has("relay") && caps.has("signed_worker") && !caps.has("direct"));
    let dual = Config::parse(&format!("{sample}fallbacks=['127.0.0.1:22','relay://127.0.0.1:23']"))?;
    let dual = dual.target("lab")?;
    let caps = dual.connector().capabilities(dual);
    assert!(caps.has("relay_fallback") && !caps.has("direct") && !caps.has("relay"));
    let lan = Config::parse(&format!("{sample}fallbacks=['127.0.0.1:22']"))?;
    let lan = lan.target("lab")?;
    assert!(lan.connector().capabilities(lan).has("direct"));
    let dynamic = Config::parse(&sample.replace("[::1]:2345", "discover"))?;
    let dyn_target = dynamic.target("lab")?;
    let caps = dyn_target.connector().capabilities(dyn_target);
    assert!(caps.has("lan_discovery") && caps.has("direct"));
    let dyn_relay = Config::parse(&format!("{sample}fallbacks=['discover','relay://127.0.0.1:23']"))?;
    let t = dyn_relay.target("lab")?;
    let caps = t.connector().capabilities(t);
    assert!(caps.has("lan_discovery") && caps.has("relay_fallback") && !caps.has("direct"));
    let fingerprint = crate::state::ssh::destination;
    assert_ne!(fingerprint(dual)?, fingerprint(lan)?);
    assert_ne!(fingerprint(lan)?, fingerprint(cfg.target("lab")?)?);
    let disabled = Config::parse(&format!("{sample}sessions=false\n"))?;
    let disabled = disabled.target("lab")?;
    let limited = disabled.connector().capabilities(disabled);
    assert!(!limited.has("shared_sessions") && !limited.has("ssh_endpoint"));
    assert!(!limited.has("sessions") && !limited.has("ports") && limited.has("tty"));
    for invalid in [
        format!("{sample}fallbacks=[]"),
        format!("{sample}fallbacks=['discover','discover://127.0.0.1']"),
        format!("{sample}fallbacks=['relay://127.0.0.1:1','discover']"),
        sample.replace("[::1]:2345", "discover://8.8.8.8"),
        sample.replace("[::1]:2345", "discover://192.168.1.23:1"),
        sample.replace("[::1]:2345", "discover://0.0.0.0"),
        sample.replace("[::1]:2345", "discover://example.invalid"),
        format!("{sample}fallbacks=['[0:0:0:0:0:0:0:1]:2345']"),
        format!("{sample}fallbacks=['relay://[::1]:2345']"),
        format!("{sample}fallbacks=['8.8.8.8:22']"),
        format!("{sample}fallbacks=['relay://127.0.0.1:2','127.0.0.1:3']"),
        format!("{sample}fallbacks=['127.0.0.1:1','127.0.0.1:2','127.0.0.1:3','127.0.0.1:4']"),
        "[targets.bad]\nkind='local'\nfallbacks=['127.0.0.1:1']".into(),
        sample.replace("[::1]:2345", "0.0.0.0:1"),
        sample.replace("[::1]:2345", "127.0.0.1:0"),
        sample.replace("[::1]:2345", "example.invalid:2"),
        sample.replace("[::1]:2345", "8.8.8.8:1"),
        sample.replace("[::1]:2345", "relay://8.8.8.8:1"),
        sample.replace("[::1]:2345", "relay://[::1]:0"),
        sample.replace("[::1]:2345", "relay://someone@127.0.0.1:1"),
        sample.replace("/work", "/other/../work"),
        sample.replace("/work", "relative"),
        sample.replace("worker_queue=true", "worker_queue=false"),
        sample.replace(&device, "short"),
        format!("{sample}ssh=['unexpected']"),
        format!("{sample}xtd_path='/tmp/unexpected'"),
        format!("{sample}port=22"),
    ] {
        assert!(Config::parse(&invalid).is_err(), "{invalid}");
    }
    Ok(())
}

#[test]
fn direct_access_requires_explicit_enablement_and_binding() -> Result<()> {
    let mut p = Pair::new()?;
    let key = key::public(&p.agent);
    let attempt = |p: &Pair,
                   signer: &Ed25519KeyPair,
                   path: &Path,
                   mode: &str,
                   rest: &[&str],
                   helper: Option<String>|
     -> Result<()> {
        let mut req = p.request(signer)?;
        let mut args = vec![mode.to_owned(), path.to_str().unwrap().to_owned()];
        args.extend(rest.iter().map(|v| v.to_string()));
        req.operation =
            Operation::Worker { channel: direct::Channel { session: None, target: "here".into(), args, helper } };
        let reply = p.server.answer(req.sign("session", signer)?, "session")?;
        ensure!(matches!(reply, Reply::Current { capacity: None, .. }), "unexpected reply");
        Ok(())
    };
    assert!(attempt(&p, &p.device, p._root.path(), "version", &[], None).is_err());
    let exe = std::env::current_exe()?;
    let hash = Some(crate::helper_version(&exe)?);
    let dir = worker(&mut p, exe, vec![key])?;
    assert!(attempt(&p, &p.device, &dir, "version", &[], None).is_err());
    attempt(&p, &p.agent, &dir, "probe", &["2"], None)?;
    attempt(&p, &p.agent, &dir, "queue-signed", &[], None)?;
    assert!(attempt(&p, &p.agent, p._root.path(), "version", &[], None).is_err());
    for (mode, rest) in [
        ("queue", vec![]),
        ("container-check", vec!["latest"]),
        ("vm-check", vec!["latest"]),
        ("run-vm", vec!["..", "1", "run"]),
        ("run-container", vec!["..", "1", "run"]),
        ("guest-files", vec!["w", "3", "run"]),
        ("keep", vec!["w", "1", "run"]),
        ("probe", vec!["3"]),
        ("run", vec!["..", "1", "run"]),
        ("watchdog", vec![]),
        ("terminal-worker", vec!["w", "1", "run"]),
        ("port", vec!["w", "1", "run", "0"]),
        ("follow", vec!["w", "1", "run", "-1"]),
        ("bash", vec!["-c", "true"]),
    ] {
        assert!(attempt(&p, &p.agent, &dir, mode, &rest, hash.clone()).is_err(), "{mode}");
    }
    let args = ["demo", "1", "run"];
    assert!(attempt(&p, &p.agent, &dir, "run", &args, None).is_err());
    assert!(attempt(&p, &p.agent, &dir, "run", &args, Some("00".repeat(32))).is_err());
    attempt(&p, &p.agent, &dir, "run", &args, hash.clone())?;
    attempt(&p, &p.agent, &dir, "container-check", &[&format!("sha256:{}", "a".repeat(64))], None)?;
    assert!(attempt(&p, &p.agent, &dir, "run-container", &args, None).is_err());
    attempt(&p, &p.agent, &dir, "run-container", &args, hash.clone())?;
    assert!(attempt(&p, &p.agent, &dir.join("demo/s1/src/../../.."), "fetch", &["*"], hash).is_err());
    let policy = dir.join("queue.toml");
    let previous = fs::read_to_string(&policy)?;
    let restricted = format!("minimum_runtime='container'\nssh_keys=[{:?}]\n{previous}", key::public(&p.agent));
    fs::write(&policy, &restricted)?;
    let pin = Some(crate::helper_version(&std::env::current_exe()?)?);
    for (mode, rest) in [
        ("run", args.to_vec()),
        ("offer", args.to_vec()),
        ("terminal", args.to_vec()),
        ("reserve", vec!["demo", "1", "run", "1", "1", "turn", "proof"]),
        ("sessions", vec![]),
        ("inventory", vec!["2"]),
        ("outputs", vec!["demo", "1", "run", ".", "bin"]),
    ] {
        let error = attempt(&p, &p.agent, &dir, mode, &rest, pin.clone()).unwrap_err();
        assert!(format!("{error:#}").contains("runtime container"), "{mode}: {error:#}");
    }
    assert!(attempt(&p, &p.agent, &dir.join("demo/s1/src"), "fetch", &["*"], pin.clone()).is_err());
    assert!(!crate::worker_queue::ssh_enabled(&dir, &key::public(&p.agent))?);
    for mode in ["run-container", "cancel", "status", "guest-files", "results", "release"] {
        attempt(&p, &p.agent, &dir, mode, &args, pin.clone())?;
    }
    fs::write(&policy, restricted.replace("'container'", "'vm'"))?;
    assert!(attempt(&p, &p.agent, &dir, "run-container", &args, pin.clone()).is_err());
    attempt(&p, &p.agent, &dir, "vm-check", &[&format!("sha256:{}", "a".repeat(64))], None)?;
    assert!(attempt(&p, &p.agent, &dir, "run-vm", &args, None).is_err());
    attempt(&p, &p.agent, &dir, "run-vm", &args, pin.clone())?;
    assert!(attempt(&p, &p.agent, &dir, "run", &args, pin.clone()).is_err());
    attempt(&p, &p.agent, &dir, "cancel", &args, pin)?;
    fs::write(&policy, previous.replace("agents=true", "agents=false"))?;
    assert!(attempt(&p, &p.agent, &dir, "probe", &["1"], None).is_err());
    Ok(())
}

pub(super) fn delegated(
    p: &Pair,
    dir: &Path,
    helper: &str,
    signer: &Ed25519KeyPair,
    expires_us: u64,
) -> Result<direct::Channel> {
    use crate::identity::worker::binding;
    let caller = key::public(&p.agent);
    let scope = binding(&Authority::open(&p.client)?, &caller, &p.peer.device, "here")?;
    let mut permit = direct::session::Permit {
        agent: caller,
        public: key::public(signer),
        helper: helper.into(),
        workspace: "sample".into(),
        slot: 1,
        lease: "l-261216-000000-01234567".into(),
        run: "261216-000001-12345678".into(),
        commit: "a".repeat(40),
        expires_us,
        signature: String::new(),
    };
    permit.signature = hex(p.agent.sign(&scope.message(dir, &permit.operation())?).as_ref());
    Ok(direct::Channel {
        target: "here".into(),
        helper: Some(helper.into()),
        args: vec![
            "follow".into(),
            dir.to_string_lossy().into_owned(),
            "sample".into(),
            "1".into(),
            permit.run.clone(),
            "0".into(),
        ],
        session: Some(Box::new(permit)),
    })
}

#[test]
fn terminal_permit_binds_agent_grant_run_lease_snapshot_and_expiry() -> Result<()> {
    let mut p = Pair::new()?;
    let exe = std::env::current_exe()?;
    let hash = crate::helper_version(&exe)?;
    let agent = key::public(&p.agent);
    let dir = worker(&mut p, exe, vec![agent])?;
    let signer = key::ephemeral()?;
    let valid = delegated(&p, &dir, &hash, &signer, crate::time::now_us() + 60_000_000)?;
    let signed = |channel| -> Result<Signed> {
        let mut req = p.request(&p.agent)?;
        req.operation = Operation::Worker { channel };
        req.sign("channel", &signer)
    };
    let check = |channel| p.server.answer(signed(channel)?, "channel");
    check(valid.clone())?;
    assert!(p.server.answer(signed(valid.clone())?, "another connection").is_err());
    let permit = valid.session.as_ref().unwrap();
    let changed = |mode: &str, rest: &[&str]| {
        let mut c = valid.clone();
        c.args.truncate(2);
        c.args[0] = mode.into();
        c.args.extend(rest.iter().map(|s| s.to_string()));
        c
    };
    let terminal = ["sample", "1", permit.run.as_str()];
    check(changed("terminal", &terminal))?;
    check(changed("release", &["sample", "1", &permit.lease]))?;
    check(changed("pack", &["sample", &permit.run, &permit.commit]))?;
    let mut machine = valid.clone();
    let token = machine.session.as_mut().unwrap();
    token.commit = "none".into();
    let scope = crate::identity::worker::binding(&Authority::open(&p.client)?, &token.agent, &p.peer.device, "here")?;
    token.signature = hex(p.agent.sign(&scope.message(&dir, &token.operation())?).as_ref());
    check(machine.clone())?;
    for args in [changed("base", &["sample"]), changed("pack", &["sample", &permit.run, &permit.commit])] {
        machine.args = args.args;
        assert!(check(machine.clone()).is_err());
    }
    for invalid in [
        changed("run", &terminal),
        changed("keys", &terminal),
        changed("keys-view", &terminal),
        changed("sessions", &[]),
        changed("attach", &[&permit.lease]),
        changed("restore", &[&permit.lease, "24", "80"]),
        changed("queue-signed", &[]),
        changed("pack", &["sample", &permit.run, &"b".repeat(40)]),
        changed("release", &["sample", "1", "other"]),
        changed("terminal", &["sample", "2", &permit.run]),
        changed("cancel", &["sample", "1", "other"]),
        changed("port", &["other", "1", &permit.run, "8080"]),
    ] {
        assert!(check(invalid).is_err());
    }
    let mut altered = valid.clone();
    altered.session.as_mut().unwrap().expires_us += 1;
    assert!(check(altered).is_err());
    let mut expired = delegated(&p, &dir, &hash, &signer, crate::time::now_us() - 1)?;
    assert!(check(expired.clone()).is_err());
    expired.args = changed("terminal-ack", &terminal).args;
    check(expired)?;
    let mut next = p.roster.clone();
    next.agents[0].name = "another".into();
    next.advance(&p.admin)?;
    commit(&p.server.state, &next)?;
    commit(&p.client, &next)?;
    assert!(check(valid).is_err());
    Ok(())
}

fn recover_shared(guest: &mut Command, client: &mut Command, shared: &str) -> Result<()> {
    // Exercise the invited member's channel with the same test signer
    // used above. A member seed is not a scoped XT_KEY for CLI commands.
    let guest_view = crate::proc::output(
        guest.args([shared, "24", "80"]),
        Some(b"\xff\xff"),
        Some(Instant::now() + Duration::from_secs(12)),
        false,
    )?;
    let output = String::from_utf8_lossy(&guest_view.stdout);
    ensure!(
        guest_view.status.success()
            && guest_view.stdout.starts_with(&[0, 0])
            && guest_view.stdout.ends_with(&[255, 255])
            && guest_view.stdout.windows(2).any(|w| w == [255, 253])
            && output.contains("welcome")
            && !output.contains("discarded"),
        "invited recovery failed: {}",
        String::from_utf8_lossy(&guest_view.stderr)
    );
    // Use the original agent's scoped key in the independent state for
    // a real PTY. Only the worker can serve this view while offline.
    let screen = read_pty(client, "first-guest")?;
    ensure!(
        screen.contains("welcome") && screen.contains("\x1b[2J") && !screen.contains("discarded"),
        "unexpected remote view"
    );
    Ok(())
}

fn read_pty(client: &mut Command, needle: &str) -> Result<String> {
    use std::{
        io::{Read, Write},
        os::fd::AsRawFd,
    };
    let (mut display, slave) = crate::pty_pair()?;
    crate::resize_pty(&display, [0, 24, 0, 80]);
    let mut viewer = client.env("TERM", "xterm-256color").stdin(slave.try_clone()?).stdout(slave).spawn()?;
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    let until = Instant::now() + Duration::from_secs(12);
    while !String::from_utf8_lossy(&bytes).contains(needle) {
        ensure!(viewer.try_wait()?.is_none() && Instant::now() < until, "remote screen unavailable");
        let mut fd = libc::pollfd { fd: display.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: display remains open for the duration of the poll.
        if unsafe { libc::poll(&mut fd, 1, 100) } > 0 {
            let n = display.read(&mut buf)?;
            bytes.extend_from_slice(&buf[..n]);
        }
    }
    display.write_all(b"\x1d")?;
    ensure!(
        crate::kind::wait_for(&mut viewer, Duration::from_secs(8))?.is_some_and(|s| s.success()),
        "remote PTY failed to detach"
    );
    Ok(String::from_utf8(bytes)?)
}

#[test]
#[ignore = "requires xt and xtd binaries and loopback"]
fn standalone_direct_worker() -> Result<()> {
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    // Synthetic members have no OS keychain entry. Use per-record
    // signatures as in the independent SSH driver.
    fs::remove_file(p.client.root.join("identity/record-key.json"))?;
    let agent = key::public(&p.agent);
    let member = key::public(&p.device);
    let guest = key::public(&key::pair(&[20; 32])?);
    p.roster.devices.push(guest.clone());
    p.roster.advance(&p.admin)?;
    commit(&p.client, &p.roster)?;
    commit(&p.server.state, &p.roster)?;
    let second = State::at(p._root.path().join("second"))?;
    install(&second, &Pin { admin: key::public(&p.admin), device: guest.clone() }, &p.roster)?;
    let dir = worker(&mut p, bins.join("xtd"), vec![agent, member, guest.clone()])?;
    let root = p._root.path().canonicalize()?;
    let repo = root.join("sample");
    fs::create_dir(&repo)?;
    let config = root.join("targets.toml");
    let isolated = |program: &Path| {
        let mut c = Command::new(program);
        c.current_dir(&repo)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &root)
            .env("TMPDIR", &root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null());
        c
    };
    fs::write(repo.join("source"), "first")?;
    for args in [
        vec!["init", "-q"],
        vec!["add", "source"],
        vec!["-c", "user.name=test", "-c", "user.email=dev@example.invalid", "commit", "-qm", "sample"],
    ] {
        ensure!(isolated(Path::new("git")).args(args).status()?.success(), "git fixture");
    }
    fs::write(repo.join("source"), "working")?;
    let mut bytes = vec![0; 300_000];
    use ring::rand::SecureRandom;
    ring::rand::SystemRandom::new().fill(&mut bytes).unwrap();
    fs::write(repo.join("new.bin"), &bytes)?;
    p.run(|p| {
        let add = |device: &str, host: &str| {
            isolated(&bins.join("xt"))
                .env("XT_CONFIG", &config)
                .env("XT_STATE_DIR", &p.client.root)
                .args(["add", "here", "--direct", host, "--worker-device", device, "--work-dir"])
                .arg(&dir)
                .args(["--slots", "2", "--tag", "pool=green", "--json"])
                .output()
        };
        let address = p.peer.address.to_string();
        assert!(!add(&key::public(&p.device), &address)?.status.success());
        assert!(!add(&key::public(&p.agent), &address)?.status.success());
        assert!(!add(&p.peer.device, "8.8.8.8:443")?.status.success());
        assert!(!config.exists());
        let added = add(&p.peer.device, &address)?;
        ensure!(added.status.success(), "{}", String::from_utf8_lossy(&added.stderr));
        let row: serde_json::Value = serde_json::from_slice(&added.stdout)?;
        assert_eq!(row["targets"][0]["worker_device"], p.peer.device);
        assert_eq!(row["targets"][0]["auto"], false);
        let client = |args: &[&str]| {
            let mut cmd = isolated(&bins.join("xt"));
            cmd.env("XT_CONFIG", &config)
                .env("XT_STATE_DIR", &p.client.root)
                .env("XT_KEY", format!("xt1_{}", hex(&[18; 32])))
                .args(args);
            cmd
        };
        let call = |args: &[&str], code: i32| -> Result<Output> {
            let mut cmd = client(args);
            let out = crate::proc::output(&mut cmd, None, Some(Instant::now() + Duration::from_secs(45)), false)?;
            ensure!(
                out.status.code() == Some(code),
                "{args:?}: {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(out)
        };
        let targets: serde_json::Value = serde_json::from_slice(&call(&["targets", "--json"], 0)?.stdout)?;
        let features = targets["targets"][0]["capabilities"]["features"].as_array().unwrap();
        for capability in ["multi_exec", "signed_worker", "direct", "tty", "sessions", "ports"] {
            assert!(features.iter().any(|f| f == capability));
        }
        call(&["targets", "--probe", "here"], 125)?;
        let probe = call(
            &[
                "__peer-io",
                &p.peer.address.to_string(),
                &p.peer.device,
                "here",
                "",
                "inventory",
                dir.to_str().unwrap(),
                "2",
            ],
            0,
        )?;
        let sample: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
        assert_eq!(sample["worker_queue"]["roster_revision"], p.roster.revision.to_string());
        assert_eq!(sample["slots"].as_array().unwrap().len(), 2);
        assert!(!dir.join("sample.git").exists());
        let direct = call(&["run","-t","here","--need","cap:no_source","--no-source","--workspace","sample","--fetch","note","--out","returned","--",
            r#"test -z "$XT_KEY$XT_COMMIT" && test ! -e source && echo machine > note && pwd"#],0)?;
        assert!(String::from_utf8(direct.stdout)?.trim().ends_with("/machine"));
        assert_eq!(fs::read(repo.join("returned/note"))?, b"machine\n");
        fs::remove_dir_all(repo.join("returned"))?;
        let held = String::from_utf8(call(&["lease","-t","here","--no-source","--ttl","60s"],0)?.stdout)?;
        call(&["exec",held.trim(),"--","echo held > state"],0)?;
        assert_eq!(call(&["exec",held.trim(),"--","cat state"],0)?.stdout,b"held\n");
        call(&["release",held.trim()],0)?;
        assert!(!dir.join("sample.git").exists() && !dir.join("machine.git").exists());
        // An agent can send an untracked binary alone through the signed
        // direct transport. Its enclosing repository stays uninitialised
        // on the worker until the separate tree run below.
        let selected = call(&["run","-t","here","--files","new.bin","--need","cap:direct","--",
            r#"test -z "$XT_KEY$XT_COMMIT" && test "$XT_DIRTY" = 1 && test ! -e source && cat new.bin"#],0)?;
        assert_eq!(selected.stdout,bytes);
        assert!(dir.join("files-sample.git").is_dir());
        assert!(!dir.join("sample.git").exists());
        let script =
            r#"test -z "$XT_KEY$XT_DIRECT_CALLER" && cp new.bin copy.bin && cat source && echo detail >&2 && exit 17"#;
        let out = call(
            &[
                "run",
                "-t",
                "here",
                "--timeout",
                "25s",
                "--need",
                "cap:direct",
                "--need",
                "pool=green",
                "--fetch",
                "copy.bin",
                "--out",
                "return",
                "--",
                script,
            ],
            17,
        )?;
        assert_eq!(out.stdout, b"working");
        assert!(String::from_utf8_lossy(&out.stderr).contains("detail"));
        assert_eq!(fs::read(repo.join("return/copy.bin"))?, bytes);
        assert!(dir.join("sample.git").is_dir());
        assert!(!repo.join("copy.bin").exists());
        let stored = || -> Result<u64> {
            let mut total = 0;
            for entry in fs::read_dir(dir.join("sample.git/objects/pack"))? {
                let entry = entry?;
                if entry.path().extension().is_some_and(|ext| ext == "pack") {
                    total += entry.metadata()?.len();
                }
            }
            Ok(total)
        };
        let cold = stored()?;
        assert!(cold >= bytes.len() as u64);
        fs::write(repo.join("source"), "edited again")?;
        let edited = call(&["run", "-t", "here", "--", "cat source; cat new.bin"], 0)?;
        assert_eq!(edited.stdout, [b"edited again".as_slice(), &bytes].concat());
        let warm = stored()? - cold;
        eprintln!("Worker Git pack bytes, first {cold}, after edit {warm}");
        assert!(warm > 0 && warm < 16384);
        // The next command can reuse all objects, even the commit itself.
        call(&["run", "-t", "here", "--", "true"], 0)?;
        let lease = String::from_utf8(call(&["lease", "-t", "here", "--ttl", "60s"], 0)?.stdout)?;
        let lease = lease.trim();
        let manage = |op: &str| -> Result<serde_json::Value> {
            let output = isolated(&bins.join("xtd")).args(["worker", op]).arg(&dir).output()?;
            ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            Ok(serde_json::from_slice(&output.stdout)?)
        };
        let drain = manage("drain")?;
        assert_eq!(drain["draining"], true);
        assert_eq!(drain["drained"], false);
        let denied = call(&["run", "-t", "here", "--", "touch should-not-start"], 125)?;
        assert!(String::from_utf8_lossy(&denied.stderr).contains("draining"));
        call(&["exec", lease, "--", "echo held > local-note"], 0)?;
        assert_eq!(call(&["exec", lease, "--", "cat local-note"], 0)?.stdout, b"held\n");
        let tty = r#"test -t 0 && test -t 1 && read word && echo "heard-$word" && echo "$word" > answer"#;
        let mut input = client(&["exec", lease, "--tty", "--timeout", "20s", "--", tty]);
        let end = Instant::now() + Duration::from_secs(35);
        let out = crate::proc::output(&mut input, Some(b"example\n"), Some(end), false)?;
        ensure!(out.status.success(), "TTY failed: {}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("heard-example"));
        assert_eq!(call(&["exec", lease, "--", "cat answer"], 0)?.stdout, b"example\n");
        assert!(
            !fs::read_dir(dir.join("run"))?
                .flatten()
                .any(|item| item.file_name().to_string_lossy().starts_with("terminal-"))
        );
        call(&["release", lease], 0)?;
        assert_eq!(manage("status")?["drained"], true);
        assert_eq!(manage("resume")?["draining"], false);
        // Renew on the original authenticated channel. Killing the holder
        // must free the worker before a second client asks it to clean up.
        {
            use std::io::{BufRead, BufReader};
            let mut live = client(&["lease", "-t", "here", "--foreground", "--ttl", "60s"])
                .stdout(Stdio::piped()).spawn()?;
            let mut id = String::new();
            BufReader::new(live.stdout.take().unwrap()).read_line(&mut id)?;
            let id = id.trim();
            ensure!(crate::lease::is_id(id), "no live grant");
            let lease = crate::lease::active(&p.client)?.into_iter().find(|l| l.id == id).context("live lease")?;
            let grant = dir.join("run").join(format!("{}.lease", lease.slot));
            assert!(grant.is_file());
            assert_eq!(call(&["exec", id, "--", "sleep 3; echo renewed"], 0)?.stdout, b"renewed\n");
            live.kill()?;
            live.wait()?;
            let end = Instant::now() + Duration::from_secs(8);
            while grant.try_exists()? {
                ensure!(Instant::now() < end, "worker kept a disconnected foreground lease");
                thread::sleep(Duration::from_millis(80));
            }
            call(&["release", id], 0)?;
        }
        // The process holding XT_KEY exits here. The session owner still
        // needs to follow the transcript and open new forwarded connections.
        let fault = &p.server.worker.as_ref().unwrap().drop_follow;
        fault.store(true, Ordering::SeqCst);
        let service = TcpListener::bind("127.0.0.1:0")?;
        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let mapping = format!("{}:{}", port.port(), service.local_addr()?.port());
        let shell = r#"test -z "$XT_KEY$XT_DIRECT_CALLER" && echo started && read word && echo "resumed-$word""#;
        let session = String::from_utf8(
            call(
                &[
                    "session", "-t", "here", "--name", "desk", "--port", &mapping, "--detach", "--ttl", "60s", "--",
                    shell,
                ],
                0,
            )?
            .stdout,
        )?;
        ensure!(crate::lease::is_id(session.trim()), "missing detached lease id");
        let stored = fs::read(p.client.root.join(format!("leases/{}.json", session.trim())))?;
        let live: crate::lease::Lease = serde_json::from_slice(&stored)?;
        let run = live.run.as_deref().context("missing session run")?;
        let helper = &live.ssh.as_ref().unwrap().helper;
        // A second allowed key can connect to the worker but it does
        // not own this terminal, even with the right run and port.
        for mode in ["keys", "keys-view", "port", "follow"] {
            let mut other = client(&[
                "__peer-io",
                &address,
                &p.peer.device,
                "here",
                helper,
                mode,
                dir.to_str().unwrap(),
                &live.workspace,
                &live.slot.to_string(),
                run,
            ]);
            other.env("XT_KEY", format!("xt1_{}", hex(&[17; 32])));
            if mode == "port" {
                other.arg(service.local_addr()?.port().to_string());
            }
            if mode == "follow" {
                other.arg("0");
            }
            let out = crate::proc::output(&mut other, None, Some(Instant::now() + Duration::from_secs(8)), false)?;
            ensure!(
                out.status.code() == Some(125) && String::from_utf8_lossy(&out.stderr).contains("wrong terminal owner"),
                "wrong signer accepted or unexpected failure for {mode}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let mut local = TcpStream::connect(port)?;
        local.set_read_timeout(Some(Duration::from_secs(8)))?;
        local.write_all(b"hello\0\xff")?;
        service.set_nonblocking(true)?;
        let end = Instant::now() + Duration::from_secs(8);
        let mut remote = loop {
            match service.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e).context("missing direct port connection"),
            }
        };
        remote.set_nonblocking(false)?;
        remote.set_read_timeout(Some(Duration::from_secs(8)))?;
        let mut packet = [0; 7];
        remote.read_exact(&mut packet)?;
        assert_eq!(&packet, b"hello\0\xff");
        remote.write_all(b"reply\0\x80")?;
        local.read_exact(&mut packet)?;
        assert_eq!(&packet, b"reply\0\x80");
        let mut attach = client(&["attach", "desk"]);
        let out =
            crate::proc::output(&mut attach, Some(b"typed\n"), Some(Instant::now() + Duration::from_secs(20)), false)?;
        ensure!(out.status.success(), "attach failed: {}", String::from_utf8_lossy(&out.stderr));
        let history = String::from_utf8(out.stdout)?;
        ensure!(history.contains("started") && history.contains("resumed-typed"), "terminal log: {history}");
        assert!(!fault.load(Ordering::SeqCst));
        assert_eq!(history.matches("started").count(), 1);
        assert!(TcpStream::connect(port).is_err());
        match local.read(&mut packet) {
            Ok(0) => (),
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => (),
            other => bail!("forwarded socket still open: {other:?}"),
        }
        assert!(
            !fs::read_dir(dir.join("run"))?
                .flatten()
                .any(|item| item.file_name().to_string_lossy().starts_with("terminal-"))
        );
        let id = String::from_utf8(
            call(&["session", "-t", "here", "--detach", "--no-source", "--ttl", "45s", "--", "sleep 40"], 0)?.stdout,
        )?;
        call(&["release", id.trim()], 0)?;
        assert!(p.client.root.join(format!("leases/{}.closed", id.trim())).is_file());
        call(&["run", "-t", "here", "--timeout", "20s", "--", "exit 255"], 255)?;
        let duplex = call(&["run", "-t", "here", "--", "cat new.bin >&2 & cat new.bin; wait"], 0)?;
        assert_eq!(duplex.stdout, bytes);
        assert!(duplex.stderr.windows(bytes.len()).any(|data| data == bytes));
        call(&["run", "-t", "here", "--timeout", "3s", "--", "sleep 60"], 124)?;
        call(&["run", "-t", "here", "--timeout", "20s", "--", "true"], 0)?;
        let script = r#"echo '<testsuite name="sample"><testcase name="a"/></testsuite>' >j.xml; echo "$XT_RUN""#;
        let report = call(&["run", "-t", "here", "--junit", "j.xml", "--artifact", "sample=new.bin", "--", script], 0)?;
        let run = std::str::from_utf8(&report.stdout)?.trim();
        let signed: serde_json::Value = serde_json::from_slice(&call(&["record", run], 0)?.stdout)?;
        let data = &signed["record"];
        assert_eq!(data["execution"]["transport"], "direct");
        assert_eq!(data["provider"]["worker_device"], p.peer.device);
        assert_eq!(data["results"]["summary"]["tests"], 1);
        assert_eq!(fs::read(repo.join("xt-out").join(run).join("artifacts/sample/new.bin"))?, bytes);
        for crash in [false, true] {
            let name = if crash { "orphan" } else { "started" };
            let script = format!(r#"echo "$XT_RUN" >>"$HOME/{name}"; sleep 30"#);
            let mut running = client(&["run", "-t", "here", "--timeout", "25s", "--", &script]).spawn()?;
            let end = Instant::now() + Duration::from_secs(20);
            let marker = dir.join(name);
            let id = loop {
                if let Ok(id) = fs::read_to_string(&marker)
                    && !id.trim().is_empty()
                {
                    break id;
                }
                ensure!(running.try_wait()?.is_none() && Instant::now() < end, "job never started");
                thread::sleep(Duration::from_millis(40));
            };
            if crash {
                running.kill()?;
                running.wait()?;
                // Never send a recovery operation to a changed destination.
                let original = fs::read_to_string(&config)?;
                fs::write(&config, original.replace("/worker", "/renamed"))?;
                let refused = call(&["cancel", id.trim()], 125)?;
                assert!(String::from_utf8_lossy(&refused.stderr).contains("destination"));
                fs::write(&config, original)?;
            }
            call(&["cancel", id.trim()], 0)?;
            if !crash {
                assert_eq!(running.wait()?.code(), Some(130));
            }
            let record = fs::read(p.client.run_dir(id.trim()).join("remote.json"))?;
            let state: serde_json::Value = serde_json::from_slice(&record)?;
            assert_eq!(state["phase"], "Discharged");
            assert_eq!(fs::read_to_string(&marker)?, id);
        }
        // Guest identity comes from a separate state directory. Exercise
        // the worker's authenticated member channel with an in-memory test
        // signer. No session file or original keyboard credential is copied.
        let helper = crate::helper_version(&bins.join("xtd"))?;
        let connect = |mode: &str| {
            let mut cmd =
                client(&["__peer-io", &address, &p.peer.device, "here", &helper, mode, dir.to_str().unwrap()]);
            cmd.env("XT_STATE_DIR", &second.root).env("XT_KEY", format!("xt1_{}", hex(&[20; 32])));
            cmd
        };
        let list = || -> Result<serde_json::Value> {
            let out = connect("sessions").output()?;
            ensure!(out.status.success(), "listing: {}", String::from_utf8_lossy(&out.stderr));
            Ok(serde_json::from_slice(&out.stdout)?)
        };
        call(&["session", "-t", "here", "--share", &key::public(&p.agent), "--detach", "--", "touch invalid"], 125)?;
        let session = |share: bool| -> Result<String> {
            let mut args = vec!["session", "-t", "here", "--detach", "--ttl", "60s"];
            if share {
                args.extend(["--share", &guest]);
            }
            args.extend([
                "--",
                r#"echo welcome; printf '\033]52;c;discarded\007'; read word; echo "first-$word"; read word; echo "second-$word"; exit 23"#,
            ]);
            Ok(String::from_utf8(call(&args, 0)?.stdout)?.trim().to_owned())
        };
        let policy = dir.join("queue.toml");
        let base = fs::read_to_string(&policy)?;
        let enable = format!("ssh_keys=['{guest}']\n{base}");
        let banner = |mode: &str, id: &str| -> Result<bool> {
            let mut cmd = connect(mode);
            cmd.arg(id);
            let out = crate::proc::output(&mut cmd, None, Some(Instant::now() + Duration::from_secs(20)), false)?;
            Ok(out.stdout.starts_with(b"SSH-2.0-"))
        };
        let private = session(false)?;
        assert_eq!(list()?["sessions"], serde_json::json!([]));
        assert!(!connect("attach").arg(&private).output()?.status.success());
        assert!(!connect("restore").args([&private, "24", "80"]).output()?.status.success());
        fs::write(&policy, &enable)?;
        assert!(!banner("ssh", &private)?);
        fs::write(&policy, &base)?;
        call(&["release", &private], 0)?;
        // Interrupt every delegated transcript connection until the other
        // device has obtained the exit receipt. No local log can serve it.
        let offline = &p.server.worker.as_ref().unwrap().offline;
        offline.store(true, Ordering::SeqCst);
        fault.store(true, Ordering::SeqCst);
        let shared = session(true)?;
        assert!(!banner("ssh", &shared)?);
        fs::write(&policy, &enable)?;
        assert!(!banner("ssh-once", &shared)?);
        assert!(banner("ssh", &shared)?);
        fs::write(&policy, &base)?;
        let active = list()?;
        assert_eq!(active["sessions"][0]["id"], shared);
        let run = active["sessions"][0]["run"].as_str().unwrap();
        let owner = |args: &[&str]| {
            let mut cmd = client(args);
            cmd.env("XT_STATE_DIR", &second.root);
            cmd
        };
        let out = owner(&["sessions", "-t", "here", "--json"]).output()?;
        ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&out.stdout)?["sessions"][0]["id"], shared);
        let open = |id: &str| -> Result<std::process::Child> {
            use std::process::Stdio;
            let mut child = connect("attach")
                .arg(id)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let mut ack = [0u8; 2];
            child.stdout.as_mut().unwrap().read_exact(&mut ack)?;
            assert_eq!(ack, [0, 0]);
            Ok(child)
        };
        let mut keys = open(&shared)?;
        let busy = owner(&["attach", "-t", "here", &shared]).output()?;
        ensure!(
            !busy.status.success() && String::from_utf8_lossy(&busy.stderr).contains("already attached"),
            "second keyboard: {}",
            String::from_utf8_lossy(&busy.stderr)
        );
        keys.stdin.as_mut().unwrap().write_all(b"\0\x06guest\n\xff\xff")?;
        let reply = keys.wait_with_output()?;
        ensure!(reply.status.success() && reply.stdout.ends_with(&[255, 255]), "guest detach: {:?}", reply);
        recover_shared(&mut connect("restore"), &mut owner(&["attach", "-t", "here", &shared]), &shared)?;
        let out = crate::proc::output(
            &mut owner(&["attach", "-t", "here", &shared]),
            Some(b"owner\n"),
            Some(Instant::now() + Duration::from_secs(12)),
            false,
        )?;
        let output = String::from_utf8(out.stdout)?;
        ensure!(
            out.status.code() == Some(23) && output.contains("first-guest") && output.contains("second-owner"),
            "handoff {} {output:?}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(output.matches("welcome").count(), 1);
        assert_eq!(list()?["sessions"], serde_json::json!([]));
        assert!(!second.root.join(format!("leases/{shared}.json")).exists());
        assert!(!fault.load(Ordering::SeqCst));
        assert_eq!(fs::metadata(p.client.log_path(run))?.len(), 0);
        offline.store(false, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(12);
        while !p.client.root.join(format!("leases/{shared}.closed")).is_file() {
            ensure!(Instant::now() < until, "original session failed to settle after reconnect");
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(p.client.read_meta(run)?.exit, Some(23));
        assert_eq!(fs::read_to_string(p.client.log_path(run))?, output);
        // A second handoff ends while the session is still live. While the
        // follower is offline the guest draws on the last row of a short
        // screen. The clean owner PTY must paint row nine, not row 24.
        offline.store(true, Ordering::SeqCst);
        fault.store(true, Ordering::SeqCst);
        let job=call(&["session","-t","here","--share",&guest,"--detach","--ttl","60s","--",
            r#"echo waiting; read word; printf '\033[?1049h\033[H\033[999;1Hmarker-%s' "$word"; read last; echo "end-$last""#],0)?;
        let id=String::from_utf8(job.stdout)?.trim().to_string();
        let listing=list()?;
        let resumed=listing["sessions"][0]["run"].as_str().unwrap();
        let mut keys=open(&id)?;
        keys.stdin.as_mut().unwrap().write_all(b"\0\0\0\x09\0\x24\0\x06guest\n")?;
        let mut seen=Vec::new();
        let mut header=[0;2];
        while !String::from_utf8_lossy(&seen).contains("marker-guest"){
            let stdout=keys.stdout.as_mut().unwrap();
            stdout.read_exact(&mut header)?;
            let len=usize::from(u16::from_be_bytes(header));
            ensure!((1..=16384).contains(&len),"unexpected guest frame");
            let mut packet=vec![0;len];
            stdout.read_exact(&mut packet)?;
            seen.extend_from_slice(&packet);
        }
        keys.stdin.as_mut().unwrap().write_all(b"\xff\xff")?;
        ensure!(keys.wait_with_output()?.status.success(),"guest resize detach");
        assert_eq!(fs::metadata(p.client.log_path(resumed))?.len(),0);
        assert!(!fault.load(Ordering::SeqCst));
        offline.store(false, Ordering::SeqCst);
        let view=read_pty(&mut client(&["attach",&id]),"marker-guest")?;
        let mut screen=avt::Terminal::new(80,24)?;
        // Detach resets the caller's terminal after painting the recovered view.
        screen.feed(view.split('\x18').next().unwrap());
        assert_eq!(screen.screen().row(8).unwrap().text().trim_end(),"marker-guest");
        let sizes=fs::read(p.client.run_dir(resumed).join("terminal-sizes"))?;
        assert_eq!(&sizes[8..12], &[0,9,0,36]);
        let out=crate::proc::output(&mut client(&["attach",&id]),Some(b"final\n"),
            Some(Instant::now()+Duration::from_secs(12)),false)?;
        ensure!(out.status.success(),"owner finish after resize");
        assert_eq!(String::from_utf8(out.stdout)?.matches("end-final").count(),1);
        // Remove the invited device during an idle attachment.
        let shared = session(true)?;
        let mut keys = open(&shared)?;
        let mut next = p.roster.clone();
        next.devices.retain(|id| id != &guest);
        next.advance(&p.admin)?;
        commit(&p.client, &next)?;
        commit(&p.server.state, &next)?;
        let until = Instant::now() + Duration::from_secs(6);
        loop {
            if let Some(status) = keys.try_wait()? {
                ensure!(!status.success(), "revoked attachment still active");
                break;
            }
            if Instant::now() > until {
                keys.kill()?;
                keys.wait()?;
                bail!("revoked keyboard stayed connected");
            }
            thread::sleep(Duration::from_millis(30));
        }
        call(&["release", &shared], 0)?;
        next.agents.clear();
        next.advance(&p.admin)?;
        commit(&p.server.state, &next)?;
        let addr = p.peer.address.to_string();
        call(&["__peer-io", &addr, &p.peer.device, "here", "", "version", dir.to_str().unwrap()], 78)?;
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated binaries, loopback, OpenSSH, sftp-server and rsync"]
fn standalone_editor() -> Result<()> {
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    fs::remove_file(p.client.root.join("identity/record-key.json"))?;
    let key = key::public(&p.agent);
    let dir = worker(&mut p, bins.join("xtd"), vec![key.clone()])?;
    let root = p._root.path().canonicalize()?;
    let config = root.join("targets.toml");
    let ssh = root.join("ssh-config");
    let policy = dir.join("queue.toml");
    let before = fs::read_to_string(&policy)?;
    let enabled = format!("ssh_keys=['{key}']\n{before}");
    let pins = format!("UserKnownHostsFile={}", root.join("pins").display());
    let xt = bins.join("xt");
    let old = "# own config\nHost example\n    User test\n";
    fs::write(&ssh, old)?;
    p.run(|p| {
        write_config(p, &config, &dir)?;
        let isolated = |exe: &Path| {
            let mut c = Command::new(exe);
            c.env_clear()
                .current_dir(&root)
                .env("PATH", "/usr/bin:/bin")
                .env("SHELL", "/bin/sh")
                .env("HOME", &root)
                .env("TMPDIR", &root)
                .env("XT_CONFIG", &config)
                .env("XT_STATE_DIR", &p.client.root)
                .env("XT_KEY", format!("xt1_{}", hex(&[18; 32])))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdin(Stdio::null());
            c
        };
        let setup = |remove: bool| -> Result<()> {
            let mut cmd = isolated(&xt);
            cmd.env_remove("XT_KEY").args(["setup", "ssh", "--config"]).arg(&ssh);
            if remove {
                cmd.arg("--uninstall");
            }
            let out = cmd.output()?;
            ensure!(out.status.success(), "SSH setup: {out:?}");
            Ok(())
        };
        setup(false)?;
        setup(false)?;
        ensure!(fs::read_to_string(&ssh)?.ends_with(old), "config lost");
        let remote = |exe: &str| {
            let mut cmd = isolated(Path::new(exe));
            cmd.arg("-F").arg(&ssh).args([
                "-o",
                &pins,
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
                "ConnectTimeout=20",
                "-o",
                "LogLevel=ERROR",
            ]);
            cmd
        };
        let run = |cmd: &mut Command, input: Option<&[u8]>, code: i32| -> Result<Output> {
            // OpenSSH exits before ProxyCommand completes reservation cleanup.
            // proc::output kills the whole group immediately on leader exit,
            // which would SIGKILL the proxy in the middle of releasing it.
            let mut child = cmd
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
                .spawn()?;
            let out = thread::scope(|scope| -> Result<Output> {
                let read = |mut stream: Box<dyn Read + Send>| -> Result<Vec<u8>> {
                    let mut bytes = Vec::new();
                    stream.read_to_end(&mut bytes)?;
                    Ok(bytes)
                };
                let stdout = child.stdout.take().unwrap();
                let stderr = child.stderr.take().unwrap();
                let out = scope.spawn(move || read(Box::new(stdout)));
                let err = scope.spawn(move || read(Box::new(stderr)));
                if let Some(data) = input {
                    let mut stdin = child.stdin.take().unwrap();
                    scope.spawn(move || {
                        let _ = stdin.write_all(data);
                    });
                }
                let Some(status) = crate::kind::wait_for(&mut child, Duration::from_secs(40))? else {
                    child.kill()?;
                    child.wait()?;
                    anyhow::bail!("timeout on {:?}", cmd.get_args());
                };
                Ok(Output { status, stdout: out.join().unwrap()?, stderr: err.join().unwrap()? })
            })?;
            ensure!(
                out.status.code() == Some(code),
                "{:?} expected {code}, got {}: {}",
                cmd.get_args(),
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(out)
        };
        let ready = || -> Result<()> {
            let until = Instant::now() + Duration::from_secs(8);
            while !crate::lease::active(&p.client)?.is_empty() {
                ensure!(
                    Instant::now() < until,
                    "SSH left an active lease: {:?}",
                    crate::lease::active(&p.client)?.iter().map(|l| l.summary()).collect::<Vec<_>>()
                );
                thread::sleep(Duration::from_millis(100));
            }
            Ok(())
        };
        run(remote("ssh").args(["here.xt", "touch forbidden"]), None, 255)?;
        ready()?;
        assert!(!dir.join("forbidden").exists());
        fs::write(&policy, &enabled)?;
        let bytes = (0..90000).map(|i| i as u8).collect::<Vec<_>>();
        let out = run(
            remote("ssh")
                .args(["here.xt", r#"test -z "$XT_KEY$XT_DIRECT_CALLER" && cat && echo detail >&2 && exit 23"#]),
            Some(&bytes),
            23,
        )?;
        ensure!(
            out.stdout == bytes && out.stderr == b"detail\n",
            "binary stream {}: {}",
            out.stdout.len(),
            String::from_utf8_lossy(&out.stderr)
        );
        ready()?;
        assert!(root.join("pins").is_file());
        let out = run(remote("ssh").args(["-tt", "here.xt", "test -t 0 && test -t 1 && echo terminal"]), None, 0)?;
        ensure!(out.stdout.starts_with(b"terminal"), "pty: {out:?}");
        fs::write(root.join("payload"), &bytes)?;
        run(remote("scp").args(["payload", "here.xt:copied"]), None, 0)?;
        assert!(fs::read(dir.join("copied"))? == bytes);
        let shell = format!("/usr/bin/ssh -F {} -o {} -o GlobalKnownHostsFile=/dev/null", ssh.display(), pins);
        run(isolated(Path::new("rsync")).args(["-e", &shell, "here.xt:copied", "returned"]), None, 0)?;
        assert!(fs::read(root.join("returned"))? == bytes);
        ready()?;
        // Exercise an editor's loopback forwarding without an external destination.
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        thread::scope(|scope| -> Result<()> {
            let echo = scope.spawn(move || -> Result<()> {
                let until = Instant::now() + Duration::from_secs(15);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => {
                            thread::sleep(Duration::from_millis(30))
                        }
                        Err(e) => return Err(e.into()),
                    }
                };
                socket.set_nonblocking(false)?;
                socket.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut buf = [0; 4];
                socket.read_exact(&mut buf)?;
                socket.write_all(&buf)?;
                Ok(())
            });
            let out = run(remote("ssh").args(["-W", &addr.to_string(), "here.xt"]), Some(b"ping"), 0)?;
            assert_eq!(out.stdout, b"ping");
            echo.join().unwrap()
        })?;
        run(remote("ssh").args(["-W", "example.invalid:443", "here.xt"]), None, 255)?;
        ready()?;
        // Reuse a live terminal's signed lease. Closing SSH must leave
        // the terminal running. A stale alias cannot fall back to HOME.
        let repo = root.join("example");
        fs::create_dir(&repo)?;
        fs::write(repo.join("source"), "checked out")?;
        for args in [
            vec!["init", "-q"],
            vec!["add", "source"],
            vec!["-c", "user.name=test", "-c", "user.email=test@example.invalid", "commit", "-qm", "demo"],
        ] {
            run(isolated(Path::new("git")).current_dir(&repo).args(args), None, 0)?;
        }
        let session = run(
            isolated(&xt).current_dir(&repo).args([
                "session",
                "-t",
                "here",
                "--detach",
                "--ttl",
                "60s",
                "--",
                "read word",
            ]),
            None,
            0,
        )?;
        let lease = std::str::from_utf8(&session.stdout)?.trim();
        let alias = format!("{lease}.here.xt");
        let out = run(remote("ssh").args([&alias, "cat source"]), None, 0)?;
        assert_eq!(out.stdout, b"checked out");
        ensure!(crate::lease::active(&p.client)?.iter().any(|l| l.id == lease), "terminal released by SSH");
        run(isolated(&xt).args(["release", lease]), None, 0)?;
        run(remote("ssh").args([&alias, "touch forbidden"]), None, 255)?;
        assert!(!dir.join("forbidden").exists());
        ready()?;
        // The editor connects to the same directory as a live terminal even
        // when a previous session staged a checkout in the same workspace.
        let session = run(
            isolated(&xt).current_dir(&repo).args([
                "session",
                "-t",
                "here",
                "--workspace",
                "example",
                "--no-source",
                "--detach",
                "--ttl",
                "60s",
                "--",
                "read word",
            ]),
            None,
            0,
        )?;
        let lease = std::str::from_utf8(&session.stdout)?.trim();
        let alias = format!("{lease}.here.xt");
        let out = run(remote("ssh").args([&alias, "test ! -e source && pwd"]), None, 0)?;
        assert!(String::from_utf8(out.stdout)?.trim().ends_with("/machine"));
        run(isolated(&xt).args(["release", lease]), None, 0)?;
        ready()?;
        // Lose the proxy after the worker accepts the connection, before
        // SSH key exchange. No client-side release is possible on SIGKILL.
        let mut proxy =
            isolated(&xt).args(["proxy", "here.xt"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let mut banner = [0; 8];
        proxy.stdout.take().unwrap().read_exact(&mut banner)?;
        assert_eq!(&banner, b"SSH-2.0-");
        let lease = crate::lease::active(&p.client)?.pop().context("expected SSH reservation")?;
        let grant = dir.join("run").join(format!("{}.lease", lease.slot));
        assert!(grant.is_file());
        proxy.kill()?;
        proxy.wait()?;
        let until = Instant::now() + Duration::from_secs(8);
        while grant.try_exists()? {
            ensure!(Instant::now() < until, "worker held temporary lease after lost SSH client");
            thread::sleep(Duration::from_millis(100));
        }
        assert!(crate::lease::needs_recovery(&p.client, "here")?);
        run(isolated(&xt).args(["release", &lease.id]), None, 0)?;
        ready()?;
        let mut live = remote("ssh")
            .args(["here.xt", "echo $$ > active-editor; exec sleep 45"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let until = Instant::now() + Duration::from_secs(20);
        while !dir.join("active-editor").is_file() {
            ensure!(Instant::now() < until && live.try_wait()?.is_none(), "SSH did not start");
            thread::sleep(Duration::from_millis(100));
        }
        let pid = fs::read_to_string(dir.join("active-editor"))?.trim().parse::<i32>()?;
        fs::write(&policy, &before)?;
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(status) = live.try_wait()? {
                assert!(!status.success());
                break;
            }
            ensure!(Instant::now() < until, "SSH stayed open after revocation");
            thread::sleep(Duration::from_millis(100));
        }
        ready()?;
        assert!(crate::process_group::gone(pid));
        setup(true)?;
        assert_eq!(fs::read_to_string(&ssh)?, old);
        Ok(())
    })
}

fn binaries(root: &Path) -> Result<PathBuf> {
    // The listener pins its helper for its lifetime. A simultaneous build
    // must not replace either executable midway through the trial.
    let source =
        std::env::var_os("XT_TEST_BINS").map(PathBuf::from).unwrap_or_else(|| "target/standalone-check/release".into());
    let stable = root.canonicalize()?.join("bin");
    fs::create_dir(&stable)?;
    for file in ["xt", "xtd"] {
        fs::copy(source.join(file), stable.join(file))?;
    }
    Ok(stable)
}

fn write_config(p: &Pair, path: &Path, dir: &Path) -> Result<()> {
    write_config_via(p, path, dir, false)
}

fn write_config_via(p: &Pair, path: &Path, dir: &Path, relayed: bool) -> Result<()> {
    let addr = if relayed { format!("relay://{}", p.peer.address) } else { p.peer.address.to_string() };
    let device = &p.peer.device;
    fs::write(
        path,
        format!(
            r#"[targets.here]
kind = 'xtd'
slots = 2
host = '{addr}'
work_dir = {dir:?}
worker_device = '{device}'
worker_queue = true
tags = ['pool=green']
"#
        ),
    )?;
    Ok(())
}

#[test]
#[ignore = "requires xt, xtd and loopback"]
fn standalone_direct_wake() -> Result<()> {
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    let root = p._root.path().canonicalize()?;
    let sleepy = key::public(&key::ephemeral()?);
    p.roster.devices.push(sleepy.clone());
    p.roster.agents[0].targets.push("sleepy".into());
    p.roster.advance(&p.admin)?;
    commit(&p.client, &p.roster)?;
    commit(&p.server.state, &p.roster)?;
    let agent = key::public(&p.agent);
    let dir = worker(&mut p, bins.join("xtd"), vec![agent.clone()])?;
    let receiver = std::net::UdpSocket::bind("127.0.0.1:0")?;
    receiver.set_read_timeout(Some(Duration::from_millis(500)))?;
    let policy = dir.join("queue.toml");
    let entry = format!("mac='02:01:02:03:04:05',broadcast='127.0.0.1',port={}", receiver.local_addr()?.port());
    fs::write(
        &policy,
        format!("{}\n[wake]\nsleepy={{ {entry} }}\nprivate={{ {entry} }}\n", fs::read_to_string(&policy)?),
    )?;
    let command = |exe: &str| {
        let mut cmd = Command::new(bins.join(exe));
        cmd.current_dir(&root)
            .env_clear()
            .env("HOME", &root)
            .env("TMPDIR", &root)
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null());
        cmd
    };
    ensure!(
        Command::new("git")
            .current_dir(&root)
            .env_clear()
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .args(["init", "-q", "sample"])
            .status()?
            .success(),
        "git init"
    );
    let repo = root.join("sample");
    ensure!(
        Command::new("git")
            .current_dir(&repo)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &root)
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "start"
            ])
            .status()?
            .success(),
        "git commit"
    );
    let auth = Authority::open(&p.client)?;
    let binding = crate::identity::worker::binding(&auth, &agent, &p.peer.device, "here")?;
    let now = crate::time::now_s();
    for (requested, signed, stamp) in
        [("sleepy", "private", now), ("private", "private", now), ("sleepy", "sleepy", now - 120)]
    {
        let signature = hex(p.agent.sign(&binding.message(&dir, &("wake", signed, stamp))?).as_ref());
        let out = command("xtd")
            .args(["1", "wake"])
            .arg(&dir)
            .args([requested, &stamp.to_string(), &agent, &signature])
            .output()?;
        ensure!(!out.status.success(), "wrong target or expired request accepted");
    }
    let mut packet = [0; 128];
    assert!(receiver.recv(&mut packet).is_err());
    p.run(|p| {
        let config=root.join("targets.toml");
        write_config(p,&config,&dir)?;
        // A second device is enrolled but its listener is offline.
        let offline = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        fs::write(&config,format!("{}\n[targets.sleepy]\nkind='xtd'\nworker_queue=true\nworker_device='{sleepy}'\nwork_dir='/tmp/sleepy'\nhost='{offline}'\nwake={{via='here',wait='2s'}}\n",fs::read_to_string(&config)?))?;
        let mut cmd=command("xt");
        cmd.current_dir(&repo).env("XT_CONFIG",&config).env("XT_STATE_DIR",&p.client.root)
            .env("XT_KEY",format!("xt1_{}",hex(&[18;32])))
            .args(["lease","-t","sleepy","--need","cap:wake","--ttl","10s"]);
        let out=crate::proc::output(&mut cmd,None,Some(Instant::now()+Duration::from_secs(25)),false)?;
        let stderr=String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.code()==Some(125) && stderr.contains("wake packet sent") && stderr.contains("did not answer"),"{stderr}");
        assert_eq!(receiver.recv(&mut packet)?,102);
        assert_eq!(&packet[..6], &[255;6]);
        assert_eq!(&packet[6..102], &[2,1,2,3,4,5].repeat(16));
        assert!(receiver.recv(&mut packet).is_err());
        assert!(crate::lease::active(&p.client)?.is_empty());
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated release binaries, loopback, Git and Python"]
fn standalone_direct_burst() -> Result<()> {
    burst(false)
}

#[test]
#[ignore = "requires isolated release binaries, loopback, Git and Python"]
fn standalone_relay_burst() -> Result<()> {
    burst(true)
}

fn burst(relayed: bool) -> Result<()> {
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    let root = p._root.path().canonicalize()?;
    let mut keys = vec![];
    let mut allowed = vec![];
    let mut devices = vec![];
    for _ in 0..6 {
        devices.push(key::public(&key::ephemeral()?));
    }
    p.roster.devices.extend(devices.clone());
    for i in 0..36 {
        let seed = key::random()?;
        let mut grant = p.roster.agents[0].clone();
        grant.name = format!("builder-{i}");
        grant.issuer = devices[i % devices.len()].clone();
        grant.key = key::public(&key::pair(&seed)?);
        allowed.push(grant.key.clone());
        keys.push(format!("xt1_{}", hex(&seed)));
        p.roster.agents.push(grant);
    }
    p.roster.advance(&p.admin)?;
    commit(&p.server.state, &p.roster)?;
    for (i, device) in devices.into_iter().enumerate() {
        let pin = Pin { admin: key::public(&p.admin), device };
        let state = State::at(root.join(format!("device-{i}")))?;
        install(&state, &pin, &p.roster)?;
        fs::remove_file(state.root.join("identity/record-key.json"))?;
    }
    let dir = worker(&mut p, bins.join("xtd"), allowed)?;
    let exercise = |p: &Pair| {
        let path = root.join("targets.toml");
        write_config_via(p, &path, &dir, relayed)?;
        let mut cmd = Command::new("python3");
        cmd.arg("tests/standalone-worker.py")
            .arg("--direct")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &root)
            .env("TMPDIR", &root);
        let input = serde_json::json!({"client": bins.join("xt"), "keys": keys, "root": root, "relay": relayed});
        let until = Instant::now() + Duration::from_secs(210);
        let result = crate::proc::output(&mut cmd, Some(&serde_json::to_vec(&input)?), Some(until), false)?;
        ensure!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        eprintln!("{}", String::from_utf8_lossy(&result.stdout));
        for i in 0..6 {
            let device = State::at(root.join(format!("device-{i}")))?;
            let month = crate::time::month(crate::time::now_s());
            let traffic = crate::state::traffic::Month::load(&device, &month).totals()["here"];
            let (used, idle) = if relayed { (traffic.relay, traffic.direct) } else { (traffic.direct, traffic.relay) };
            assert_eq!(used.launch_channels, 6, "device {i}: {traffic:?}");
            assert!(used.connections > 6 && used.sent_bytes > 0 && used.received_bytes > 0);
            assert_eq!(idle.connections, 0);
        }
        Ok(())
    };
    if relayed { relay_trial::with_relay(&mut p, exercise) } else { p.run(exercise) }
}

#[test]
#[ignore = "requires isolated xt and xtd binaries, loopback and Python"]
fn standalone_direct_managed_image() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    fs::remove_file(p.client.root.join("identity/record-key.json"))?;
    let agent = key::public(&p.agent);
    let dir = worker(&mut p, bins.join("xtd"), vec![agent])?;
    let root = p._root.path().canonicalize()?;
    let config = root.join("targets.toml");
    let queue = dir.join("queue.toml");
    fs::write(&queue, format!("minimum_runtime='container'\n{}", fs::read_to_string(&queue)?))?;
    let client = root.join("engine");
    let socket = root.join("fixture");
    let image = format!("sha256:{}", "a".repeat(64));
    let manifest = format!("sha256:{}", "b".repeat(64));
    fs::write(&client, include_str!("../../../../tests/fake-container.py"))?;
    fs::set_permissions(&client, fs::Permissions::from_mode(0o700))?;
    fs::write(
        dir.join("container.toml"),
        format!(
            "images=[{image:?}]\n[engine]\nclient={client:?}\nsocket={socket:?}\n[[engine.sources]]\nimage={image:?}\nmanifest={manifest:?}\nrepository='registry.example/team/runner'\narch='arm64'\n"
        ),
    )?;
    p.run(|p| {
        write_config(p, &config, &dir)?;
        fs::write(
            &config,
            format!(
                "{}runtime='container'\nimage={image:?}\nimage_manifest={manifest:?}\negress=[]\n",
                fs::read_to_string(&config)?
            ),
        )?;
        let mut cmd = Command::new(bins.join("xt"));
        cmd.current_dir(&root)
            .env_clear()
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", &root)
            .env("XT_CONFIG", &config)
            .env("XT_STATE_DIR", &p.client.root)
            .env("XT_KEY", format!("xt1_{}", hex(&[18; 32])))
            .stdin(Stdio::null())
            .args([
                "run",
                "-t",
                "here",
                "--no-source",
                "--workspace",
                "sample",
                "--need",
                "cap:direct",
                "--need",
                "cap:managed_image",
                "--timeout",
                "30s",
                "--",
                "true",
            ]);
        let out = crate::proc::output(&mut cmd, None, Some(Instant::now() + Duration::from_secs(45)), false)?;
        ensure!(out.status.code() == Some(17), "{}: {}", out.status, String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout, b"trial\n");
        let run = fs::read_dir(p.client.root.join("runs"))?.next().unwrap()?.path();
        let usage: serde_json::Value = serde_json::from_slice(&fs::read(run.join("usage.json"))?)?;
        assert_eq!(usage["image_manifest"], manifest);
        assert_eq!(usage["image_pulled"], true);
        assert_eq!(usage["removed"], true);
        assert!(!usage.to_string().contains("registry.example"));

        // Keep the worker and caller keys unchanged, but switch this caller
        // back to the ordinary host target. No command may be launched.
        write_config(p, &config, &dir)?;
        let mut host = Command::new(bins.join("xt"));
        host.current_dir(&root)
            .env_clear()
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", &root)
            .env("XT_CONFIG", &config)
            .env("XT_STATE_DIR", &p.client.root)
            .env("XT_KEY", format!("xt1_{}", hex(&[18; 32])))
            .stdin(Stdio::null())
            .args([
                "run",
                "-t",
                "here",
                "--no-source",
                "--workspace",
                "sample",
                "--timeout",
                "15s",
                "--",
                "echo unexpected",
            ]);
        let denied = crate::proc::output(&mut host, None, Some(Instant::now() + Duration::from_secs(30)), false)?;
        assert_eq!(denied.status.code(), Some(125), "{denied:?}");
        assert!(String::from_utf8_lossy(&denied.stderr).contains("runtime"), "{denied:?}");
        assert!(denied.stdout.is_empty());
        assert_eq!(fs::read_to_string(root.join("calls"))?.lines().filter(|s| *s == "start").count(), 1);
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated xt and xtd binaries and loopback"]
fn standalone_direct_toolchains() -> Result<()> {
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    fs::remove_file(p.client.root.join("identity/record-key.json"))?;
    let agent = key::public(&p.agent);
    let dir = worker(&mut p, bins.join("xtd"), vec![agent])?;
    let root = p._root.path().canonicalize()?;
    let config = root.join("targets.toml");
    let source = root.join("owner-source");
    let program = b"#!/bin/sh\nif [ \"$1\" = --version ]; then echo v52.8.1; else echo paired-$1; fi\n";
    fs::write(&source, program)?;
    let sha = hex(ring::digest::digest(&ring::digest::SHA256, program).as_ref());
    fs::write(
        dir.join("toolchains.toml"),
        format!(
            "[[package]]\ntool='node'\nversion='52.8.1'\nsource={source:?}\nsha256='{sha}'\n[[package]]\ntool='acme-build'\nversion='52.8.1'\nsource={source:?}\nsha256='{sha}'\n"
        ),
    )?;
    p.run(|p| {
        write_config(p, &config, &dir)?;
        fs::write(&config, format!("{}toolchains=true\n", fs::read_to_string(&config)?))?;
        let mut cmd = Command::new(bins.join("xt"));
        cmd.current_dir(&root)
            .env_clear()
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", &root)
            .env("XT_CONFIG", &config)
            .env("XT_STATE_DIR", &p.client.root)
            .env("XT_KEY", format!("xt1_{}", hex(&[18; 32])))
            .stdin(Stdio::null())
            .args([
                "run",
                "-t",
                "here",
                "--no-source",
                "--workspace",
                "sample",
                "--need",
                "cap:direct",
                "--need",
                "tool:node@52",
                "--need",
                "tool:acme-build@52",
                "--need",
                "acme-build>=52.8",
                "--timeout",
                "25s",
                "--",
                "node trial && acme-build second",
            ]);
        let out = crate::proc::output(&mut cmd, None, Some(Instant::now() + Duration::from_secs(45)), false)?;
        ensure!(out.status.success(), "{}: {}", out.status, String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout, b"paired-trial\npaired-second\n");
        assert!(dir.join("toolchain-cache").join(&sha).is_file());
        let run = fs::read_dir(p.client.root.join("runs"))?.next().unwrap()?.path();
        let usage: serde_json::Value = serde_json::from_slice(&fs::read(run.join("usage.json"))?)?;
        assert_eq!(usage["toolchains"][0]["tool"], "acme-build");
        assert_eq!(usage["toolchains"][1]["tool"], "node");
        assert_eq!(usage["toolchains"][0]["sha256"], sha);
        assert!(!usage.to_string().contains("owner-source"));
        Ok(())
    })
}

#[test]
#[ignore = "requires isolated xt and xtd binaries, loopback and a cached Linux image"]
fn standalone_direct_container() -> Result<()> {
    container_trial(false)
}

#[test]
#[ignore = "requires isolated xt and xtd binaries, loopback and a cached Linux image"]
fn standalone_relay_container() -> Result<()> {
    container_trial(true)
}

fn container_trial(relayed: bool) -> Result<()> {
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    fs::remove_file(p.client.root.join("identity/record-key.json"))?;
    let agent = key::public(&p.agent);
    let dir = worker(&mut p, bins.join("xtd"), vec![agent])?;
    let image = std::env::var("XT_TEST_CONTAINER_IMAGE")?;
    let client = std::env::var("XT_TEST_CONTAINER_CLIENT")?;
    let socket = std::env::var("XT_TEST_CONTAINER_SOCKET")?;
    ensure!(crate::worker_container::valid_image(&image), "need a cached image ID");
    fs::write(
        dir.join("container.toml"),
        format!("images=[{image:?}]\n[engine]\nclient={client:?}\nsocket={socket:?}\n"),
    )?;
    let root = p._root.path().canonicalize()?;
    let repo = root.join("sample");
    fs::create_dir(&repo)?;
    let config = root.join("targets.toml");
    let isolated = |program: &Path| {
        let mut c = Command::new(program);
        c.current_dir(&repo)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &root)
            .env("TMPDIR", &root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null());
        c
    };
    fs::write(repo.join("source"), "first")?;
    for args in [
        vec!["init", "-q"],
        vec!["add", "source"],
        vec!["-c", "user.name=test", "-c", "user.email=dev@example.invalid", "commit", "-qm", "sample"],
    ] {
        ensure!(isolated(Path::new("git")).args(args).status()?.success(), "git fixture");
    }
    fs::write(repo.join("source"), "working")?;

    let exercise = |p: &Pair| {
        write_config_via(p, &config, &dir, relayed)?;
        fs::write(
            &config,
            format!("{}runtime='container'\nimage={image:?}\negress=[]\n", fs::read_to_string(&config)?),
        )?;
        let mut cmd = isolated(&bins.join("xt"));
        cmd.env("XT_CONFIG", &config)
            .env("XT_STATE_DIR", &p.client.root)
            .env("XT_KEY", format!("xt1_{}", hex(&[18; 32])))
            .args([
                "run",
                "-t",
                "here",
                "--need",
                if relayed { "cap:relay" } else { "cap:direct" },
                "--need",
                "cap:offline",
                "--need",
                "runtime:container",
                "--timeout",
                "25s",
                "--fetch",
                "output",
                "--out",
                "received",
                "--",
                r#"set -eu
test "$(cat source)" = working
test -z "${XT_KEY:-}"
test ! -e /sys/class/net/eth0
test ! -e /var/run/docker.sock
printf 'return\000value' > output
printf done
exit 17"#,
            ]);
        let out = crate::proc::output(&mut cmd, None, Some(Instant::now() + Duration::from_secs(60)), false)?;
        ensure!(out.status.code() == Some(17), "{}: {}", out.status, String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout, b"done");
        assert_eq!(fs::read(repo.join("received/output"))?, b"return\0value");
        let run = fs::read_dir(p.client.root.join("runs"))?.next().unwrap()?.path();
        let usage: serde_json::Value = serde_json::from_slice(&fs::read(run.join("usage.json"))?)?;
        assert_eq!(usage["image"], image);
        assert_eq!(usage["removed"], true);
        assert_eq!(usage["offline"], true);
        assert_eq!(usage["exit"], 17);
        assert!(!dir.join("sample/s1/src").exists());
        assert!(
            !fs::read_dir(dir.join("run"))?.flatten().any(|e| e.file_name().to_string_lossy().starts_with("guest-"))
        );
        Ok(())
    };
    if relayed { relay_trial::with_relay(&mut p, exercise) } else { p.run(exercise) }
}
