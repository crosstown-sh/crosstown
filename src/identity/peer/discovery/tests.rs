use super::*;
use clap::Parser;

#[test]
fn signed_answer_is_bound_to_worker_target_nonce_and_source() -> Result<()> {
    let signer = key::ephemeral()?;
    let device = key::public(&signer);
    let q = query(&device, "office", &[22; 32]);
    let link = Link { local: "192.168.12.4".parse()?, mask: "255.255.255.0".parse()? };
    let endpoint: SocketAddrV4 = "192.168.12.44:4321".parse()?;
    let from = "192.168.12.44:7890".parse()?;
    let bytes = answer(&q, endpoint, &signer);
    assert_eq!(accept(&bytes, from, link, &q, &device), Some(endpoint.into()));
    for i in [0, 8, 40, 44, 46, 109] {
        let mut modified = bytes;
        modified[i] ^= 1;
        assert!(accept(&modified, from, link, &q, &device).is_none());
    }
    for n in 0..bytes.len() {
        assert!(accept(&bytes[..n], from, link, &q, &device).is_none());
    }
    assert!(accept(&[0; 111], from, link, &q, &device).is_none());
    assert!(accept(&bytes, from, link, &q, &key::public(&key::ephemeral()?)).is_none());
    assert!(accept(&bytes, from, link, &query(&device, "other", &[22; 32]), &device).is_none());
    assert!(accept(&bytes, from, link, &query(&device, "office", &[23; 32]), &device).is_none());
    assert!(accept(&bytes, "192.168.12.45:1234".parse()?, link, &q, &device).is_none());
    for invalid in
        ["192.168.12.44:0", "192.168.12.0:1", "192.168.12.255:1", "192.168.13.44:1", "8.8.8.8:1", "127.0.0.1:1"]
    {
        let reply = answer(&q, invalid.parse()?, &signer);
        assert!(accept(&reply, invalid.parse()?, link, &q, &device).is_none());
    }
    Ok(())
}

#[test]
fn discover_is_opt_in_for_a_listening_worker_only() {
    let worker = ["peer", "--worker-dir", "/work", "--allow-key", "key", "--listen", "127.0.0.1:0"];
    assert!(!Serve::try_parse_from(worker).unwrap().discover);
    assert!(Serve::try_parse_from(worker.into_iter().chain(["--discover"])).unwrap().discover);
    assert!(Serve::try_parse_from(["peer", "--listen", "127.0.0.1:0", "--discover"]).is_err());
    assert!(
        Serve::try_parse_from([
            "peer",
            "--relay",
            "127.0.0.1:45",
            "--worker-dir",
            "/work",
            "--allow-key",
            "k",
            "--discover"
        ])
        .is_err()
    );
}
