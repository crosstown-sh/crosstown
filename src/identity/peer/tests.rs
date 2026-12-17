mod jobs;
use super::super::{install, roster_path};
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct Pair {
    _root: tempfile::TempDir,
    server: Server,
    client: State,
    peer: Peer,
    admin: Ed25519KeyPair,
    device: Ed25519KeyPair,
    agent: Ed25519KeyPair,
    roster: Roster,
}

impl Pair {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let host = State::at(root.path().join("host"))?;
        let client = State::at(root.path().join("client"))?;
        let admin = key::ephemeral()?;
        let device = key::pair(&[17; 32])?;
        let agent = key::pair(&[18; 32])?;
        let receiver = key::pair(&[19; 32])?;
        let mut roster = Roster::signed(&admin, 1, vec![key::public(&device), key::public(&receiver)])?;
        roster.agents.push(agent::Grant {
            name: "builder".into(),
            key: key::public(&agent),
            issuer: key::public(&device),
            expires: crate::time::now_s() + 3600,
            targets: vec!["here".into()],
            secrets: vec!["PRIVATE_NAME".into()],
            period: agent::Period::Lifetime,
            budget_usd_micros: 0,
        });
        roster.advance(&admin)?;
        for (state, member) in [(&host, &receiver), (&client, &device)] {
            install(state, &Pin { admin: key::public(&admin), device: key::public(member) }, &roster)?;
        }
        let peer = Peer {
            device: key::public(&receiver),
            address: "127.0.0.1:0".parse()?,
            target: Some("here".into()),
            json: true,
        };
        let cfg = Config::parse("[targets.here]\nkind='local'\nslots=2\ntags=['toolchain:blue']\n")?;
        let offered = Offered::from_config(&cfg, "here", true)?;
        let auth = Authority::open(&host)?;
        let server = Server::new(host, auth, Arc::new(receiver), Some(offered))?;
        Ok(Self { _root: root, client, server, admin, device, agent, roster, peer })
    }
    fn request(&self, signer: &Ed25519KeyPair) -> Result<Request> {
        request(&Authority::open(&self.client)?, key::public(signer), &self.peer.device, self.peer.target.as_deref())
    }
    fn probe(&self, signer: &Ed25519KeyPair) -> Result<(u64, Option<Capacity>)> {
        exchange(&self.client, &self.peer, signer, Authority::open(&self.client)?)
    }
    fn run(&mut self, test: impl FnOnce(&Self) -> Result<()>) -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        self.peer.address = listener.local_addr()?;
        let stop = AtomicBool::new(false);
        struct Shutdown<'a>(&'a AtomicBool);
        impl Drop for Shutdown<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let server = &self.server;
        thread::scope(|scope| {
            scope.spawn(|| server.listen(Some(listener), None, || stop.load(Ordering::Acquire)).unwrap());
            let _stop = Shutdown(&stop);
            test(self)
        })
    }
}

fn commit(state: &State, roster: &Roster) -> Result<()> {
    let mut auth = Authority::open(state)?;
    advance(&mut auth, roster.clone())
}

#[test]
fn probe_uses_live_slots_and_discloses_no_hold_reason_or_grant_details() -> Result<()> {
    Pair::new()?.run(|p| {
        let host = &p.server.state;
        let slot = host.try_slot("here", 1)?.unwrap();
        host.hold("here", "private reason")?;
        let (revision, capacity) = p.probe(&p.device)?;
        assert_eq!(revision, 2);
        let c = capacity.unwrap();
        assert!(c.held);
        assert_eq!((c.slots, c.free), (2, 1));
        assert!(c.tags.contains(&"toolchain:blue".into()));
        drop(slot);
        let (_, capacity) = p.probe(&p.agent)?;
        assert_eq!(capacity.unwrap().free, 2);
        let req = p.request(&p.agent)?.sign("channel", &p.agent)?;
        let response = p.server.answer(req, "channel")?;
        let text = serde_json::to_string(&response)?;
        for private in ["private reason", "PRIVATE_NAME", "builder", "roster", &key::public(&p.device)] {
            assert!(!text.contains(private));
        }
        Ok(())
    })
}

#[test]
fn pushes_and_pulls_newer_rosters_before_sampling_and_never_refreshes_agents() -> Result<()> {
    Pair::new()?.run(|p| {
        let mut newer = p.roster.clone();
        newer.advance(&p.admin)?;
        commit(&p.client, &newer)?;
        assert!(p.probe(&p.agent).is_err());
        assert_eq!(p.probe(&p.device)?.0, 3);
        assert_eq!(p.probe(&p.agent)?.0, 3);
        newer.advance(&p.admin)?;
        commit(&p.server.state, &newer)?;
        assert!(p.probe(&p.agent).is_err());
        let stale = p.request(&p.device)?.sign("first", &p.device)?;
        assert!(matches!(p.server.answer(stale, "first")?, Reply::Refresh { .. }));
        let (revision, capacity) = p.probe(&p.device)?;
        assert_eq!(revision, 4);
        assert_eq!(capacity.unwrap().free, 2);
        assert_eq!(p.probe(&p.agent)?.0, 4);
        newer.agents.clear();
        newer.advance(&p.admin)?;
        commit(&p.server.state, &newer)?;
        assert!(p.probe(&p.agent).is_err());
        let mut revoked = p.request(&p.agent)?;
        revoked.membership = Membership::Agent { revision: newer.revision, proof: newer.signature.clone() };
        assert!(p.server.answer(revoked.sign("session", &p.agent)?, "session").is_err());
        newer.devices.retain(|id| id != &key::public(&p.device));
        newer.advance(&p.admin)?;
        commit(&p.server.state, &newer)?;
        assert!(p.probe(&p.device).is_err());
        assert_eq!(trusted(&Authority::open(&p.client)?)?.1.revision, 4);
        Ok(())
    })
}

#[test]
fn server_identity_and_each_tls_channel_are_bound_to_the_request() -> Result<()> {
    Pair::new()?.run(|p| {
        let connect = |id: &str| tls::connect(TcpStream::connect(p.peer.address)?, id, Instant::now() + TIMEOUT);
        assert!(connect(&key::public(&p.device)).is_err());
        let (mut first, session) = connect(&p.peer.device)?;
        let signed = p.request(&p.device)?.sign(&session, &p.device)?;
        send(&mut first, &signed)?;
        assert!(matches!(receive::<Reply>(&mut first)?, Reply::Current { .. }));
        drop(first);
        let (mut next, other) = connect(&p.peer.device)?;
        assert_ne!(session, other);
        send(&mut next, &signed)?;
        assert!(matches!(receive::<Reply>(&mut next)?, Reply::Refused {}));
        drop(next);
        let socket = TcpStream::connect(p.peer.address)?;
        assert!(tls::connect(socket, &p.peer.device, Instant::now()).is_err());
        Ok(())
    })
}

#[test]
fn destination_signature_operation_and_explicit_target_opt_in_are_mandatory() -> Result<()> {
    let mut p = Pair::new()?;
    let mut altered = p.request(&p.device)?.sign("s", &p.device)?;
    altered.request.operation = Operation::Sync {};
    assert!(p.server.answer(altered, "s").is_err());
    for field in ["recipient", "admin", "operation", "caller", "roster", "version"] {
        let mut req = p.request(&p.device)?;
        let outsider = key::ephemeral()?;
        let mut signer = &p.device;
        match field {
            "recipient" => req.recipient = key::public(&outsider),
            "admin" => req.admin = key::public(&outsider),
            "operation" => req.operation = Operation::Probe { target: "other".into() },
            "caller" => {
                signer = &outsider;
                req.caller = key::public(signer);
            }
            "roster" => {
                let mut roster = p.roster.clone();
                roster.advance(&outsider)?;
                req.membership = Membership::Device { roster };
            }
            _ => req.version = 2,
        }
        assert!(p.server.answer(req.sign("s", signer)?, "s").is_err(), "{field}");
    }
    p.server.offered.as_mut().unwrap().allow_agents = false;
    assert!(p.server.answer(p.request(&p.agent)?.sign("s", &p.agent)?, "s").is_err());
    p.server.offered = None;
    assert!(p.server.answer(p.request(&p.device)?.sign("s", &p.device)?, "s").is_err());
    p.peer.target = None;
    assert!(p.request(&p.agent).is_err());
    p.run(|p| {
        assert!(p.probe(&p.device)?.1.is_none());
        Ok(())
    })
}

#[test]
fn concurrent_newer_updates_converge_and_daemon_remembers_highest_revision() -> Result<()> {
    let p = Pair::new()?;
    let advance_to = |revision| -> Result<Reply> {
        let mut req = p.request(&p.device)?;
        let roster = Roster::signed(&p.admin, revision, p.roster.devices.clone())?;
        req.membership = Membership::Device { roster };
        p.server.answer(req.sign("s", &p.device)?, "s")
    };
    assert!(advance_to(2).is_err()); // trusted signature, conflicting grants
    thread::scope(|s| {
        let older = s.spawn(|| advance_to(3));
        assert!(matches!(advance_to(4)?, Reply::Current { revision: 4, .. }));
        if let Ok(Reply::Current { revision, .. }) = older.join().unwrap() {
            assert_eq!(revision, 3);
        }
        Ok::<_, anyhow::Error>(())
    })?;
    assert!(matches!(advance_to(3)?,Reply::Refresh{roster} if roster.revision==4));
    let root = super::super::directory(&p.server.state);
    std::fs::remove_file(roster_path(&root, 4))?;
    assert!(advance_to(5).is_err());
    Ok(())
}

#[test]
fn private_endpoints_and_framing_are_bounded() -> Result<()> {
    for addr in ["0.0.0.0:1", "[::]:2", "203.0.113.1:3", "100.128.0.0:4", "[::ffff:127.0.0.1]:5"] {
        assert!(!private(addr.parse()?));
    }
    for addr in ["[::1]:1", "[fd01::1]:2", "100.64.0.1:1", "192.168.1.1:3", "10.1.1.1:0"] {
        assert!(private(addr.parse()?));
    }
    for n in [0, 1, LIMIT as u32 + 1, u32::MAX] {
        assert!(receive::<Signed>(&mut n.to_be_bytes().as_slice()).is_err());
    }
    let mut buf = vec![];
    assert!(send(&mut buf, &"a".repeat(LIMIT)).is_err());
    assert!(buf.is_empty());
    send(&mut buf, &serde_json::json!({"result":"current","revision":2,"proof":"invalid","unexpected":true}))?;
    assert!(receive::<Reply>(&mut buf.as_slice()).is_err());
    Ok(())
}

#[test]
#[ignore = "requires the isolated release client and optional Node with Ajv"]
fn standalone_peer_contract() -> Result<()> {
    use std::process::{Command, Stdio};
    Pair::new()?.run(|p| {
        let client = std::path::Path::new("target/standalone-check/release/xt").canonicalize()?;
        let run = |seed: u8, target: Option<&str>| {
            let mut cmd = Command::new(&client);
            cmd.env_clear()
                .current_dir(p._root.path())
                .env("HOME", p._root.path())
                .env("XT_CONFIG", p._root.path().join("empty.toml"))
                .env("XT_STATE_DIR", &p.client.root)
                .env("XT_KEY", format!("xt1_{}", hex(&[seed; 32])))
                .args(["peer", &p.peer.device, "--address", &p.peer.address.to_string(), "--json"]);
            if let Some(name) = target {
                cmd.args(["--target", name]);
            }
            cmd.output()
        };
        for (seed, target) in [(17, Some("here")), (18, None), (18, Some("other")), (19, Some("here"))] {
            let out = run(seed, target)?;
            assert!(!out.status.success() && out.stdout.is_empty());
        }
        let out = run(18, Some("here"))?;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let report: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report["capacity"]["free"], 2);
        assert_eq!(report["revision"], "2");
        let mut frames = vec![];
        for signer in [&p.device, &p.agent] {
            let signed = p.request(signer)?.sign("session", signer)?;
            frames.push(serde_json::to_value(&signed)?);
            frames.push(serde_json::to_value(p.server.answer(signed, "session")?)?);
        }
        let mut req = p.request(&p.device)?;
        req.operation = Operation::Sync {};
        let signed = req.sign("session", &p.device)?;
        frames.push(serde_json::to_value(&signed)?);
        frames.push(serde_json::to_value(p.server.answer(signed, "session")?)?);
        let mut next = p.roster.clone();
        next.agents.clear();
        next.advance(&p.admin)?;
        commit(&p.server.state, &next)?;
        let revoked = run(18, Some("here"))?;
        assert!(!revoked.status.success() && revoked.stdout.is_empty());
        frames.push(serde_json::to_value(
            p.server.answer(p.request(&p.device)?.sign("session", &p.device)?, "session")?,
        )?);
        frames.push(serde_json::to_value(Reply::Refused {})?);
        for signer in [&p.device, &p.agent] {
            let mut req = p.request(signer)?;
            req.operation = Operation::Worker {
                channel: direct::Channel {
                    session: None,
                    target: "here".into(),
                    helper: None,
                    args: vec!["inventory".into(), "/work".into(), "2".into()],
                },
            };
            frames.push(serde_json::to_value(req.sign("session", signer)?)?);
        }
        let signer = key::ephemeral()?;
        let mut channel = jobs::delegated(
            p,
            std::path::Path::new("/work"),
            &"c".repeat(64),
            &signer,
            crate::time::now_us() + 60_000_000,
        )?;
        for (mode, value) in [("follow", "0"), ("port", "8080")] {
            let mut req = p.request(&p.agent)?;
            channel.args[0] = mode.into();
            channel.args[5] = value.into();
            req.operation = Operation::Worker { channel: channel.clone() };
            frames.push(serde_json::to_value(req.sign("session", &signer)?)?);
        }
        let mut child = Command::new("node").arg("tests/standalone-peer.mjs").stdin(Stdio::piped()).spawn()?;
        serde_json::to_writer(child.stdin.take().unwrap(), &serde_json::json!({"frames":frames,"report":report}))?;
        assert!(child.wait()?.success());
        Ok(())
    })
}

// Both directions use separate bounded pipes, as they do inside an SSH
// channel. Keep the production keychain out of the test.
fn transfer(p: &Pair, device: &str, target: &str, unlocked: bool) -> Result<()> {
    use super::super::pair::Vault;
    use zeroize::Zeroizing;
    let mut keys = std::collections::BTreeMap::new();
    if unlocked {
        keys.insert(key::public(&p.device), Zeroizing::new([17; 32]));
        keys.insert(p.peer.device.clone(), Zeroizing::new([19; 32]));
    }
    let vault = Vault::Memory(keys);
    let (a, b) = io::pipe()?;
    let (c, d) = io::pipe()?;
    let until = Instant::now() + Duration::from_secs(4);
    let outgoing = ssh::Pipes::new(a, d, until)?;
    let incoming = ssh::Pipes::new(c, b, until)?;
    let auth = Authority::open(&p.client)?;
    let stamp = ssh::fingerprint(&auth, device)?;
    let host = State { root: p.server.state.root.clone() };
    let work = std::path::Path::new("/worker");
    thread::scope(|s| {
        let handle = s.spawn(|| ssh::respond(incoming, host, work, "here", &stamp, &vault));
        let received = ssh::reconcile(outgoing, &p.client, auth, device, work, target, &vault);
        let sent = handle.join().unwrap();
        received?;
        sent
    })
}

fn revision(state: &State) -> Result<u64> {
    Ok(trusted(&Authority::open(state)?)?.1.revision)
}

#[test]
fn member_sync_moves_revocations_both_ways_and_skips_a_locked_keychain_on_a_match() -> Result<()> {
    let p = Pair::new()?;
    let host = &p.server.state;
    let sync = |unlocked| transfer(&p, &p.peer.device, "here", unlocked);
    sync(false)?;
    let mut next = p.roster.clone();
    next.agents.clear();
    next.advance(&p.admin)?;
    commit(&p.client, &next)?;
    assert!(sync(false).is_err());
    assert_eq!(revision(host)?, 2);
    sync(true)?;
    assert_eq!(revision(host)?, 3);
    assert!(!Authority::open(host)?.permits(&key::public(&p.agent)));
    sync(false)?;
    next.devices.push(key::public(&key::ephemeral()?));
    next.advance(&p.admin)?;
    commit(host, &next)?;
    sync(true)?;
    assert_eq!(revision(&p.client)?, 4);
    sync(false)?;
    Ok(())
}

#[test]
fn member_sync_checks_worker_pin_target_and_current_caller_before_disclosure() -> Result<()> {
    let p = Pair::new()?;
    let mut next = p.roster.clone();
    let other = key::public(&key::ephemeral()?);
    next.devices.push(other.clone());
    next.advance(&p.admin)?;
    commit(&p.client, &next)?;
    assert!(transfer(&p, &other, "here", true).is_err());
    assert!(transfer(&p, &p.peer.device, "different", true).is_err());
    assert_eq!(revision(&p.server.state)?, 2);
    next.devices.retain(|id| id != &key::public(&p.device));
    next.agents.clear();
    next.advance(&p.admin)?;
    commit(&p.server.state, &next)?;
    assert!(transfer(&p, &p.peer.device, "here", true).is_err());
    assert_eq!(revision(&p.client)?, 3);
    assert_eq!(revision(&p.server.state)?, 4);
    Ok(())
}

#[test]
fn member_sync_refuses_conflicting_revisions_and_never_waits_for_an_identity_writer() -> Result<()> {
    let p = Pair::new()?;
    let mut next = p.roster.clone();
    next.advance(&p.admin)?;
    commit(&p.client, &next)?;
    let guard = p.server.state.lock("identity.lock")?;
    assert!(transfer(&p, &p.peer.device, "here", true).is_err());
    drop(guard);
    assert_eq!(revision(&p.server.state)?, 2);
    let mut conflict = p.roster.clone();
    conflict.agents.clear();
    conflict.advance(&p.admin)?;
    commit(&p.server.state, &conflict)?;
    assert!(transfer(&p, &p.peer.device, "here", true).is_err());
    assert!(Authority::open(&p.client)?.permits(&key::public(&p.agent)));
    assert!(!Authority::open(&p.server.state)?.permits(&key::public(&p.agent)));
    Ok(())
}

#[test]
fn member_sync_handles_a_roster_larger_than_a_pipe_buffer() -> Result<()> {
    let p = Pair::new()?;
    let mut next = p.roster.clone();
    next.agents[0].secrets = (0..3600).map(|i| format!("LONG_SYNTHETIC_NAME_{i}")).collect();
    next.advance(&p.admin)?;
    assert!(serde_json::to_vec(&next)?.len() > 65536);
    commit(&p.client, &next)?;
    transfer(&p, &p.peer.device, "here", true)?;
    assert_eq!(revision(&p.server.state)?, 3);
    next.advance(&p.admin)?;
    commit(&p.server.state, &next)?;
    transfer(&p, &p.peer.device, "here", true)?;
    assert_eq!(revision(&p.client)?, 4);
    Ok(())
}

#[test]
fn member_sync_stalled_input_and_output_obey_the_channel_deadline() -> Result<()> {
    let (input, _sender) = io::pipe()?;
    let (_receiver, output) = io::pipe()?;
    let mut pipe = ssh::Pipes::new(input, output, Instant::now() + Duration::from_millis(60))?;
    assert_eq!(pipe.read_exact(&mut [0]).unwrap_err().kind(), io::ErrorKind::TimedOut);
    let (input, _sender) = io::pipe()?;
    let (_receiver, output) = io::pipe()?;
    let mut pipe = ssh::Pipes::new(input, output, Instant::now() + Duration::from_millis(60))?;
    assert_eq!(pipe.write_all(&vec![1; 512 * 1024]).unwrap_err().kind(), io::ErrorKind::TimedOut);
    Ok(())
}

#[test]
#[ignore = "requires isolated release binaries and a local git repository fixture"]
fn standalone_roster_revocation_stops_an_already_waiting_worker_ticket() -> Result<()> {
    use std::{
        fs,
        os::unix::fs::DirBuilderExt,
        path::Path,
        process::{Command, Stdio},
    };
    let p = Pair::new()?;
    let root = p._root.path().canonicalize()?;
    let client = Path::new("target/standalone-check/release/xt").canonicalize()?;
    let ssh = Path::new("tests/fake-ssh").canonicalize()?;
    let work = root.join("worker");
    let repo = root.join("app");
    let stale = State::at(root.join("stale"))?;
    let identity = stale.root.join("identity");
    fs::DirBuilder::new().mode(0o700).create(&identity)?;
    for item in ["pin.json", "roster-00000000000000000002.json"] {
        fs::copy(p.client.root.join("identity").join(item), identity.join(item))?;
    }
    let cfg = root.join("targets.toml");
    fs::create_dir(&repo)?;
    fs::create_dir_all(work.join("run"))?;
    let busy = fs::File::create(work.join("run/1.lock"))?;
    busy.lock()?;
    fs::write(
        work.join("queue.toml"),
        format!("slots=1\n[trust]\nstate_dir={:?}\ntarget='here'\nallow_agents=true\n", p.server.state.root),
    )?;
    fs::write(
        &cfg,
        format!(
            "[targets.here]\nkind='ssh'\nhost='stand-in.invalid'\nwork_dir={work:?}\nssh=[{ssh:?}]\nslots=1\nworker_queue=true\nworker_device={:?}\n",
            p.peer.device
        ),
    )?;
    let isolated = |program: &Path| {
        let mut cmd = Command::new(program);
        cmd.current_dir(&repo)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TMPDIR", &root)
            .stdin(Stdio::null());
        cmd
    };
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=trial",
            "-c",
            "user.email=trial@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "start",
        ],
    ] {
        ensure!(isolated(Path::new("git")).args(args).status()?.success(), "git fixture");
    }
    let mut cmd = isolated(&client);
    cmd.env("XT_STATE_DIR", &stale.root)
        .env("XT_CONFIG", &cfg)
        .env("XT_KEY", format!("xt1_{}", hex(&[18; 32])))
        .args(["run", "-t", "here", "--timeout", "20s", "--", "touch unexpected"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let check = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(14);
        let waiting = || -> Option<usize> {
            let bytes = fs::read(work.join("run/worker-queue.json")).ok()?;
            let parsed: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
            Some(parsed["waiting"].as_array()?.len())
        };
        while waiting() != Some(1) {
            ensure!(child.try_wait()?.is_none() && Instant::now() < deadline, "no waiting agent");
            thread::sleep(Duration::from_millis(40));
        }
        let mut newer = p.roster.clone();
        newer.agents.clear();
        newer.advance(&p.admin)?;
        commit(&p.client, &newer)?;
        transfer(&p, &p.peer.device, "here", true)?;
        while child.try_wait()?.is_none() {
            ensure!(Instant::now() < deadline, "worker never withdrew ticket");
            thread::sleep(Duration::from_millis(40));
        }
        assert_eq!(revision(&stale)?, 2);
        assert_eq!(revision(&p.server.state)?, 3);
        assert_eq!(waiting(), Some(0));
        assert!(!work.join("app.git").exists());
        Ok(())
    })();
    if check.is_err() {
        let _ = child.kill();
    }
    let out = child.wait_with_output()?;
    let err = String::from_utf8_lossy(&out.stderr);
    check.with_context(|| format!("worker trial: {err}"))?;
    ensure!(out.status.code() == Some(125) && err.contains("revoked"), "agent was not refused: {err}");
    Ok(())
}
