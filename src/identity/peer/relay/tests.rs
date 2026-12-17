use super::*;
use clap::Parser;

#[test]
fn explicit_worker_and_private_sources() -> Result<()> {
    let device = key::public(&key::ephemeral()?);
    let args = ["relay", "--listen", "192.168.1.5:0", "--worker-device", &device];
    assert!(Options::try_parse_from(args).is_err());
    for (source, ok) in [("100.96.0.1", true), ("::1", true), ("0.0.0.0", false), ("::", false), ("8.8.8.8", false)] {
        let parsed = Options::try_parse_from(args.into_iter().chain(["--allow-from", source]))?;
        assert_eq!(parsed.validate().is_ok(), ok);
    }
    Ok(())
}

#[test]
fn rejects_wrong_worker_and_reused_proof() -> Result<()> {
    let worker = key::ephemeral()?;
    let other = key::ephemeral()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let options = Options { listen: addr, worker_device: key::public(&worker), allow_from: vec![addr.ip()] };
    let stop = AtomicBool::new(false);
    thread::scope(|scope| -> Result<()> {
        let stopped = &stop;
        let service = scope.spawn(move || listen(listener, options, || stopped.load(Ordering::Acquire)));
        let checks = (|| -> Result<()> {
            let mut old = Vec::new();
            for i in 0..3 {
                let mut socket = TcpStream::connect_timeout(&addr, WAIT)?;
                socket.set_read_timeout(Some(WAIT))?;
                socket.write_all(REGISTER)?;
                let mut nonce = [0; 32];
                socket.read_exact(&mut nonce)?;
                let message = challenge(&nonce);
                if i == 0 {
                    old = worker.sign(&message).as_ref().to_vec();
                    continue;
                }
                let proof = if i == 1 { other.sign(&message).as_ref().to_vec() } else { old.clone() };
                socket.write_all(&proof)?;
                assert_eq!(socket.read(&mut [0])?, 0);
            }
            let mut caller = TcpStream::connect_timeout(&addr, WAIT)?;
            // With no authenticated worker a request must expire before TLS.
            assert!(join(&mut caller, &key::public(&worker), Instant::now() + TIMEOUT).is_err());
            Ok(())
        })();
        stop.store(true, Ordering::Release);
        service.join().unwrap()?;
        checks
    })
}
