mod routes;
use super::*;
use std::io::{BufRead, BufReader};

struct Relay(std::process::Child);
impl Drop for Relay {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|s| s.is_none()) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
#[ignore = "requires xt, xtd and loopback"]
fn standalone_relay_worker() -> Result<()> {
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    let root = p._root.path().canonicalize()?;
    let repo = root.join("sample");
    fs::create_dir(&repo)?;
    let config = root.join("targets.toml");
    fs::remove_file(p.client.root.join("identity/record-key.json"))?;
    let agent = key::public(&p.agent);
    let dir = worker(&mut p, bins.join("xtd"), vec![agent])?;
    let state = p.client.root.clone();
    let cmd = |binary: &str| {
        let mut c = Command::new(bins.join(binary));
        c.env_clear()
            .current_dir(&repo)
            .env("HOME", &root)
            .env("TMPDIR", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("XT_CONFIG", &config)
            .env("XT_STATE_DIR", &state)
            .stdin(Stdio::null());
        c
    };
    let join = |addr, device: &str| -> Result<TcpStream> {
        let mut socket = TcpStream::connect_timeout(&addr, TIMEOUT)?;
        relay::join(&mut socket, device, Instant::now() + TIMEOUT)?;
        Ok(socket)
    };
    // A caller can't select another destination or bypass the source list.
    let (blocked, addr) = start(&p, "192.168.10.10")?;
    assert!(join(addr, &p.peer.device).is_err());
    drop(blocked);
    with_relay(&mut p, |p| {
        let addr = p.peer.address;
        assert!(join(addr, &key::public(&p.device)).is_err());
        let address = format!("relay://{addr}");
        let added = cmd("xt")
            .args(["add", "here", "--direct", &address, "--worker-device", &p.peer.device, "--work-dir"])
            .arg(&dir)
            .args(["--slots", "2", "--json"])
            .output()?;
        ensure!(added.status.success(), "{}", String::from_utf8_lossy(&added.stderr));
        let client = |args: &[&str], code: i32| -> Result<Output> {
            let mut c = cmd("xt");
            c.env("XT_KEY", format!("xt1_{}", hex(&[18; 32]))).args(args);
            let out = crate::proc::output(&mut c, None, Some(Instant::now() + Duration::from_secs(60)), false)?;
            ensure!(
                out.status.code() == Some(code),
                "{args:?} {} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(out)
        };
        // An allowed IP and even an enrolled device still need the worker account's explicit grant.
        let mut request = p.request(&p.device)?;
        request.operation = Operation::Worker {
            channel: direct::Channel {
                target: "here".into(),
                session: None,
                helper: None,
                args: vec!["version".into(), dir.to_str().unwrap().into()],
            },
        };
        let (mut io, binding) = tls::connect(join(addr, &p.peer.device)?, &p.peer.device, Instant::now() + TIMEOUT)?;
        send(&mut io, &request.sign(&binding, &p.device)?)?;
        assert!(matches!(receive::<Reply>(&mut io)?, Reply::Refused {}));
        drop(io);
        let base = ["run", "-t", "here", "--workspace", "sample", "--no-source"];
        let script = r#"echo "$XT_RUN" >> "$HOME/ran"; echo "$XT_RUN"; dd if=/dev/urandom of=blob bs=1024 count=257 2>/dev/null && cp blob "$HOME/expected-blob""#;
        client(&[&base[..], &["--need", "cap:direct", "--", script]].concat(), 125)?;
        assert!(!dir.join("ran").exists());
        let out =
            client(&[&base[..], &["--need", "cap:relay", "--artifact", "sample=blob", "--", script]].concat(), 0)?;
        let run = std::str::from_utf8(&out.stdout)?.trim();
        let signed: serde_json::Value = serde_json::from_slice(&client(&["record", run], 0)?.stdout)?;
        assert_eq!(signed["record"]["execution"]["transport"], "relay");
        assert_eq!(signed["record"]["provider"]["worker_device"], p.peer.device);
        let returned = fs::read(repo.join("xt-out").join(run).join("artifacts/sample/blob"))?;
        assert_eq!(returned.len(), 257 * 1024);
        ensure!(returned == fs::read(dir.join("expected-blob"))?, "relay changed the artifact");
        assert_eq!(fs::read_to_string(dir.join("ran"))?, format!("{run}\n"));
        let targets = cmd("xt").args(["targets", "--json"]).output()?;
        let data: serde_json::Value = serde_json::from_slice(&targets.stdout)?;
        let traffic = &data["targets"][0]["traffic"];
        assert_eq!(traffic["direct"]["connections"], 0);
        assert_eq!(traffic["relay"]["launch_channels"], 1);
        assert!(traffic["relay"]["received_bytes"].as_u64().is_some_and(|n| n > 257 * 1024), "{traffic}");
        let output = client(
            &[
                &base[..],
                &[
                    "--fetch",
                    "too-big",
                    "--out",
                    "received",
                    "--",
                    "dd if=/dev/zero of=too-big bs=1048576 count=9 2>/dev/null",
                ],
            ]
            .concat(),
            0,
        )?;
        ensure!(
            String::from_utf8_lossy(&output.stderr).contains("relay limit"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(repo.join("received").is_dir());
        assert!(!repo.join("received/too-big").exists());
        client(&[&base[..], &["--", "exit 17"]].concat(), 17)?;
        Ok(())
    })
}

fn start(p: &Pair, ip: &str) -> Result<(Relay, SocketAddr)> {
    let mut relay = Relay(
        Command::new(p._root.path().join("bin/xtd"))
            .env_clear()
            .env("HOME", p._root.path())
            .stdin(Stdio::null())
            .args(["relay", "--listen", "127.0.0.1:0", "--worker-device", &p.peer.device, "--allow-from", ip])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let mut line = String::new();
    BufReader::new(relay.0.stdout.take().unwrap()).read_line(&mut line)?;
    let (host, key) = line.trim().split_once(' ').context("relay failed to start")?;
    ensure!(key == p.peer.device, "wrong device");
    Ok((relay, host.strip_prefix("relay://").unwrap().parse()?))
}

pub(super) fn with_relay(p: &mut Pair, exercise: impl FnOnce(&Pair) -> Result<()>) -> Result<()> {
    with_endpoints(p, None, |p, _| exercise(p))
}

fn with_endpoints(
    p: &mut Pair,
    listener: Option<TcpListener>,
    exercise: impl FnOnce(&Pair, u32) -> Result<()>,
) -> Result<()> {
    let (mut service, addr) = start(p, "127.0.0.1")?;
    p.peer.address = addr;
    let stop = AtomicBool::new(false);
    let signer = key::pair(&[19; 32])?;
    thread::scope(|scope| -> Result<()> {
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let (server, stop, signer) = (&p.server, &stop, &signer);
        scope.spawn(move || relay::offer(server, signer, addr, listener, || stop.load(Ordering::Acquire)).unwrap());
        let _guard = Stop(stop);
        exercise(p, service.0.id())
    })?;
    // SAFETY: the test owns this still unreaped child.
    unsafe {
        libc::kill(service.0.id() as i32, libc::SIGTERM);
    }
    ensure!(service.0.wait()?.success(), "relay shutdown");
    let mut logs = String::new();
    service.0.stderr.take().unwrap().read_to_string(&mut logs)?;
    assert!(logs.contains("bytes to worker") && logs.contains("bytes to callers"), "{logs}");
    assert!(!logs.contains("sample") && !logs.contains("blob"));
    Ok(())
}
