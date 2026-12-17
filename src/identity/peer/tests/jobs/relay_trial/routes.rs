use super::*;

#[test]
#[ignore = "requires isolated xt and xtd binaries and loopback"]
fn standalone_paired_routes() -> Result<()> {
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    let root = p._root.path().canonicalize()?;
    let repo = root.join("sample");
    fs::create_dir(&repo)?;
    fs::remove_file(p.client.root.join("identity/record-key.json"))?;
    let agent = key::public(&p.agent);
    let dir = worker(&mut p, bins.join("xtd"), vec![agent])?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let direct = listener.local_addr()?.to_string();
    with_endpoints(&mut p, Some(listener), |p, relay_pid| {
        let relay = format!("relay://{}", p.peer.address);
        let unavailable = TcpListener::bind("127.0.0.1:0")?.local_addr()?.to_string();
        let command = |config: &Path| {
            let mut cmd = Command::new(bins.join("xt"));
            cmd.env_clear()
                .current_dir(&repo)
                .env("HOME", &root)
                .env("PATH", "/usr/bin:/bin")
                .env("TMPDIR", &root)
                .env("XT_STATE_DIR", &p.client.root)
                .env("XT_CONFIG", config)
                .stdin(Stdio::null());
            cmd
        };
        let setup = |name: &str, first: &str, extra: &[&str]| -> Result<PathBuf> {
            let path = root.join(format!("{name}.toml"));
            let mut add = command(&path);
            add.args(["add", "here", "--direct", first, "--worker-device", &p.peer.device, "--work-dir"])
                .arg(&dir)
                .args(["--slots", "2", "--json"]);
            for host in extra {
                add.args(["--fallback", host]);
            }
            let result = add.output()?;
            ensure!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
            let preview: serde_json::Value = serde_json::from_slice(&result.stdout)?;
            assert_eq!(preview["targets"][0]["fallbacks"], serde_json::json!(extra));
            Ok(path)
        };
        let call = |config: &Path, args: &[&str]| -> Result<Output> {
            let mut cmd = command(config);
            cmd.env("XT_KEY", format!("xt1_{}", hex(&[18; 32]))).args(args);
            crate::proc::output(&mut cmd, None, Some(Instant::now() + Duration::from_secs(45)), false)
        };
        let run = |cfg: &Path, index: usize, transport: &str| -> Result<String> {
            let script = r#"echo "$XT_RUN" >> "$HOME/ran"; echo "$XT_RUN"; echo ok > small"#;
            let out = call(
                cfg,
                &[
                    "run",
                    "-t",
                    "here",
                    "--workspace",
                    "sample",
                    "--no-source",
                    "--need",
                    "cap:relay_fallback",
                    "--fetch",
                    "small",
                    "--",
                    script,
                ],
            )?;
            ensure!(out.status.success(), "{} {}", out.status, String::from_utf8_lossy(&out.stderr));
            let id = std::str::from_utf8(&out.stdout)?.trim();
            let record = call(cfg, &["record", id])?;
            let record: serde_json::Value = serde_json::from_slice(&record.stdout)?;
            let execution = &record["record"]["execution"];
            assert_eq!(execution["transport"], transport);
            assert_eq!(execution["route_index"], index);
            assert_eq!(record["record"]["provider"]["worker_device"], p.peer.device);
            assert_eq!(fs::read(repo.join("xt-out").join(id).join("small"))?, b"ok\n");
            Ok(id.into())
        };

        let first = setup("first", &direct, &[&relay])?;
        let alternate = setup("alternate", &unavailable, &[&direct, &relay])?;
        let last = setup("last", &unavailable, &[&relay])?;
        let ids = [run(&first, 0, "direct")?, run(&alternate, 1, "direct")?, run(&last, 1, "relay")?];
        let read = |args: &[&str]| -> Result<serde_json::Value> {
            let output = command(&last).args(args).output()?;
            ensure!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            Ok(serde_json::from_slice(&output.stdout)?)
        };
        let targets = read(&["targets", "--json"])?;
        let stats = &targets["targets"][0]["traffic"];
        assert_eq!(stats["direct"]["launch_channels"], 2);
        assert_eq!(stats["relay"]["launch_channels"], 1);
        for kind in ["direct", "relay"] {
            for count in ["sent_bytes", "received_bytes", "connections"] {
                assert!(stats[kind][count].as_u64().is_some_and(|n| n > 0));
            }
        }
        let report = read(&["usage", "--json"])?;
        assert_eq!(report["month"], stats["month"]);
        assert_eq!(report["traffic"]["here"]["direct"], stats["direct"]);
        assert_eq!(report["traffic"]["here"]["relay"], stats["relay"]);
        let agent_targets: serde_json::Value = serde_json::from_slice(&call(&last, &["targets", "--json"])?.stdout)?;
        assert_eq!(agent_targets["targets"][0]["name"], "here");
        assert!(agent_targets["targets"][0].get("traffic").is_none());
        // A responding but untrusted endpoint must not cause a dial to
        // the healthy worker next in the list. Probe one actual helper
        // operation so placement and availability retries are irrelevant.
        let wrong = TcpListener::bind("127.0.0.1:0")?;
        let wrong_addr = wrong.local_addr()?.to_string();
        let fake = tls::server(Arc::new(key::ephemeral()?))?;
        let cfg = setup("wrong", &wrong_addr, &[&direct, &relay])?;
        wrong.set_nonblocking(true)?;
        thread::scope(|scope| -> Result<()> {
            let server = scope.spawn(move || -> Result<()> {
                let until = Instant::now() + TIMEOUT;
                loop {
                    match wrong.accept() {
                        Ok((socket, _)) => {
                            assert!(tls::accept(socket, fake, until).is_err());
                            return Ok(());
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < until => {
                            thread::sleep(Duration::from_millis(5))
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            });
            let address = format!("{wrong_addr},{direct},{relay}");
            let out =
                call(&cfg, &["__peer-io", &address, &p.peer.device, "here", "", "version", dir.to_str().unwrap()])?;
            server.join().unwrap()?;
            assert!(!out.status.success() && out.stdout.is_empty(), "wrong key fell back");
            assert!(String::from_utf8_lossy(&out.stderr).contains("TLS"), "{}", String::from_utf8_lossy(&out.stderr));
            Ok(())
        })?;
        assert_eq!(read(&["targets", "--json"])?["targets"][0]["traffic"], *stats, "failed TLS was counted");
        assert_eq!(fs::read_to_string(dir.join("ran"))?, format!("{}\n", ids.join("\n")));

        // Start through the relay. Restore the primary for status and cancel,
        // then tear down the original connection during the actual command.
        let finished = AtomicBool::new(false);
        let interrupted = dir.join("interrupted");
        thread::scope(|scope| -> Result<()> {
            let trigger = scope.spawn(|| -> Result<()> {
                let until = Instant::now() + Duration::from_secs(20);
                while !interrupted.exists() {
                    ensure!(Instant::now() < until && !finished.load(Ordering::Acquire), "never launched");
                    thread::sleep(Duration::from_millis(10));
                }
                let listener = TcpListener::bind(&unavailable)?;
                // SAFETY: with_endpoints owns the unreaped test relay until
                // this scope and all of its children have finished.
                ensure!(unsafe { libc::kill(relay_pid as i32, libc::SIGTERM) } == 0, "could not stop relay");
                p.server.listen(Some(listener), None, || finished.load(Ordering::Acquire))
            });
            let out = call(
                &last,
                &[
                    "run",
                    "-t",
                    "here",
                    "--workspace",
                    "sample",
                    "--no-source",
                    "--timeout",
                    "30s",
                    "--",
                    r#"echo "$XT_RUN" >> "$HOME/interrupted"; sleep 25"#,
                ],
            );
            finished.store(true, Ordering::Release);
            trigger.join().unwrap()?;
            let out = out?;
            assert!(!out.status.success(), "interrupted stream reported success");
            Ok(())
        })?;
        let interrupted = fs::read_to_string(interrupted)?;
        assert_eq!(interrupted.lines().count(), 1, "lost launch replayed");
        let signed = call(&last, &["record", interrupted.trim()])?;
        let record: serde_json::Value = serde_json::from_slice(&signed.stdout)?;
        assert_eq!(record["record"]["execution"]["transport"], "relay");
        assert_eq!(record["record"]["execution"]["route_index"], 1);
        assert_eq!(record["record"]["provider"]["phase"], "Discharged", "direct cleanup not confirmed");
        Ok(())
    })
}
