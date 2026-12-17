use super::*;
use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivateKeyDer};
use std::{net::TcpListener, process::Command, sync::Arc};
use ureq::tls::{Certificate, RootCerts, TlsConfig};

#[test]
#[ignore = "requires loopback and OpenSSL with req -addext"]
fn standalone_tool_https() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let openssl = |args: &[&str]| -> Result<()> {
        let out = Command::new("openssl").args(args).current_dir(path).output()?;
        ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(())
    };
    openssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-subj",
        "/CN=Test Root",
        "-days",
        "1",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-keyout",
        "root.key",
        "-out",
        "root.pem",
    ])?;
    openssl(&[
        "req",
        "-new",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-subj",
        "/CN=localhost",
        "-keyout",
        "server.key",
        "-out",
        "server.csr",
    ])?;
    fs::write(path.join("extensions"), "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\n")?;
    openssl(&[
        "x509",
        "-req",
        "-in",
        "server.csr",
        "-CA",
        "root.pem",
        "-CAkey",
        "root.key",
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        "extensions",
        "-outform",
        "DER",
        "-out",
        "server.der",
    ])?;
    openssl(&["x509", "-in", "root.pem", "-outform", "DER", "-out", "root.der"])?;
    openssl(&["pkcs8", "-topk8", "-nocrypt", "-in", "server.key", "-outform", "DER", "-out", "server-key.der"])?;
    let ca = fs::read(path.join("root.der"))?;
    let trusted =
        TlsConfig::builder().root_certs(RootCerts::new_with_certs(&[Certificate::from_der(&ca).to_owned()])).build();
    let key = PrivateKeyDer::Pkcs8(fs::read(path.join("server-key.der"))?.into());
    let server = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![fs::read(path.join("server.der"))?.into()], key)?,
    );
    for (status, body, trust, error) in [
        ("200 OK", "verified", true, ""),
        ("302 Found", "verified", true, "status 302"),
        ("200 OK", "modified", true, "checksum mismatch"),
        ("200 OK", "verified", false, "download failed"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let pkg = Package {
            tool: "node".into(),
            version: "52.8.1".into(),
            sha256: crate::identity::hex(ring::digest::digest(&ring::digest::SHA256, b"verified").as_ref()),
            source: format!("https://{addr}/tool"),
            format: Format::Binary,
            prefix: String::new(),
            also: vec![],
            version_arg: None,
        };
        pkg.validate()?;
        let config = server.clone();
        let peer = std::thread::spawn(move || -> Result<()> {
            listener.set_nonblocking(true)?;
            let end = Instant::now() + Duration::from_secs(6);
            let socket = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(e) => return Err(e.into()),
                }
            };
            drop(listener);
            socket.set_nonblocking(false)?;
            socket.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut stream = StreamOwned::new(ServerConnection::new(config)?, socket);
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                let mut b = [0u8; 1];
                stream.read_exact(&mut b)?;
                req.push(b[0]);
                ensure!(req.len() < 8192, "oversized request");
            }
            ensure!(req.starts_with(b"GET /tool HTTP/1.1\r\n"), "unexpected request");
            write!(
                stream,
                "HTTP/1.1 {status}\r\nLocation: /other\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )?;
            stream.flush()?;
            Ok(())
        });
        let mut out = tempfile::tempfile()?;
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let result = if trust {
            download(&mut out, &pkg, deadline, &|| Ok(()), trusted.clone())
        } else {
            fetch(&mut out, &pkg, deadline, &|| Ok(()))
        };
        let sent = peer.join().unwrap();
        if trust {
            sent?;
        } else {
            assert!(sent.is_err());
        }
        if error.is_empty() {
            result?;
            let mut actual = String::new();
            out.read_to_string(&mut actual)?;
            assert_eq!(actual, body);
        } else {
            let reason = result.unwrap_err().to_string();
            assert!(reason.contains(error), "{reason}");
        }
    }
    Ok(())
}
