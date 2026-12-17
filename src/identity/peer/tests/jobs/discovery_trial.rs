use super::*;

// The only interface selected by this test is loopback. Use the actual
// CLI, transport helper, signed worker and result path with disposable keys.
#[test]
#[ignore = "requires isolated xt and xtd binaries and loopback multicast"]
fn standalone_lan_discovery() -> Result<()> {
    let mut p = Pair::new()?;
    let bins = binaries(p._root.path())?;
    fs::remove_file(p.client.root.join("identity/record-key.json"))?;
    let agent = key::public(&p.agent);
    let dir = worker(&mut p, bins.join("xtd"), vec![agent])?;
    let root = p._root.path().canonicalize()?;
    let repo = root.join("sample");
    fs::create_dir(&repo)?;
    let config = root.join("targets.toml");
    let client = p.client.root.clone();
    let device = p.peer.device.clone();
    let call = |args: &[&str], agent: bool| -> Result<Vec<u8>> {
        let mut cmd = Command::new(bins.join("xt"));
        cmd.env_clear()
            .current_dir(&repo)
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", &root)
            .env("XT_STATE_DIR", &client)
            .env("XT_CONFIG", &config)
            .stdin(Stdio::null())
            .args(args);
        if agent {
            cmd.env("XT_KEY", format!("xt1_{}", hex(&[18; 32])));
        }
        let out = crate::proc::output(&mut cmd, None, Some(Instant::now() + Duration::from_secs(45)), false)?;
        ensure!(out.status.success(), "{args:?} {} {}", out.status, String::from_utf8_lossy(&out.stderr));
        Ok(out.stdout)
    };
    call(
        &[
            "add",
            "here",
            "--direct",
            "discover://127.0.0.1",
            "--work-dir",
            dir.to_str().unwrap(),
            "--worker-device",
            &device,
            "--slots",
            "2",
        ],
        false,
    )?;
    let initial = fs::read_to_string(&config)?;
    let launch = |index: usize| -> Result<String> {
        let script = r#"echo "$XT_RUN" >> "$HOME/ran"; echo "$XT_RUN"; echo done > small"#;
        let result = call(
            &[
                "run",
                "-t",
                "here",
                "--workspace",
                "sample",
                "--no-source",
                "--need",
                "cap:lan_discovery",
                "--need",
                "cap:direct",
                "--fetch",
                "small",
                "--",
                script,
            ],
            true,
        )?;
        let id = std::str::from_utf8(&result)?.trim();
        let record: serde_json::Value = serde_json::from_slice(&call(&["record", id], true)?)?;
        let exec = &record["record"]["execution"];
        assert_eq!(exec["transport"], "direct");
        assert_eq!(exec["route_index"], index);
        assert_eq!(exec["discovered"].as_bool(), (index == 0).then_some(true));
        assert_eq!(record["record"]["provider"]["worker_device"], device);
        assert_eq!(fs::read(repo.join("xt-out").join(id).join("small"))?, b"done\n");
        Ok(id.to_owned())
    };
    let signer = key::pair(&[19; 32])?;
    // A different target on the same machine must not answer this
    // query, and a missing answer must be a connectivity failure.
    let other = discovery::Responder::open("127.0.0.1:9".parse()?, &device, "other")?;
    discovery::while_serving(Some(other), &signer, || -> Result<()> {
        let err = discovery::find(Some(std::net::Ipv4Addr::LOCALHOST), &device, "here", Instant::now() + TIMEOUT)
            .unwrap_err();
        assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::TimedOut);
        Ok(())
    })?;
    let mut ids = vec![];
    let mut old = None;
    for _ in 0..2 {
        p.run(|p| {
            let addr = p.peer.address;
            assert_ne!(old, Some(addr));
            old = Some(addr);
            let responder = discovery::Responder::open(addr, &device, "here")?;
            discovery::while_serving(Some(responder), &signer, || -> Result<()> {
                ids.push(launch(0)?);
                Ok(())
            })
        })?;
        assert_eq!(fs::read_to_string(&config)?, initial);
    }
    // With discovery off, use only the configured fallback, even if
    // earlier runs found a different address for the same device.
    p.run(|p| {
        fs::write(&config, format!("{initial}\nfallbacks=['{}']\n", p.peer.address))?;
        ids.push(launch(1)?);
        Ok(())
    })?;
    assert_eq!(fs::read_to_string(dir.join("ran"))?, format!("{}\n", ids.join("\n")));
    Ok(())
}
