//! Pinned TLS 1.3 server raw public key, with a per-connection exporter for
//! the caller's separate, signed application request. No CA or DNS fallback.
use super::super::{hex, verifying_key};
use anyhow::{Context, Result, ensure};
use ring::signature::{Ed25519KeyPair, KeyPair};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, Error, ServerConfig, ServerConnection, SignatureAlgorithm,
    SignatureScheme, StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{ring::default_provider, verify_tls13_signature_with_raw_key},
    pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime, alg_id},
    server::AlwaysResolvesServerRawPublicKeys,
    sign::{CertifiedKey, Signer, SigningKey, public_key_to_spki},
    version::TLS13,
};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    sync::Arc,
    time::{Duration, Instant},
};

const PROTOCOL: &[u8] = b"crosstown-peer/1";
const BINDING: &[u8] = b"EXPORTER-crosstown-peer-v1";
const ED: SignatureScheme = SignatureScheme::ED25519;

// Reuse the existing device signer without exporting its seed into a TLS
// credential file. Only the server certificate proof uses this adapter.
#[derive(Clone)]
struct DeviceKey(Arc<Ed25519KeyPair>);

impl std::fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceKey")
    }
}

impl SigningKey for DeviceKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered.contains(&ED).then(|| Box::new(self.clone()) as Box<dyn Signer>)
    }
    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(public_key_to_spki(&alg_id::ED25519, self.0.public_key().as_ref()))
    }
    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ED25519
    }
}

impl Signer for DeviceKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(self.0.sign(msg).as_ref().to_vec())
    }
    fn scheme(&self) -> SignatureScheme {
        ED
    }
}

#[derive(Debug)]
struct Expected(SubjectPublicKeyInfoDer<'static>);

impl ServerCertVerifier for Expected {
    fn requires_raw_public_keys(&self) -> bool {
        true
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![ED]
    }
    fn verify_server_cert(
        &self,
        presented: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if !chain.is_empty() || presented.as_ref() != self.0.as_ref() {
            return Err(Error::General("unexpected peer device key".into()));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("peer requires TLS 1.3".into()))
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        if cert.as_ref() != self.0.as_ref() || sig.scheme != ED {
            return Err(Error::General("wrong peer signing key".into()));
        }
        verify_tls13_signature_with_raw_key(msg, &self.0, sig, &default_provider().signature_verification_algorithms)
    }
}

pub(super) fn server(key: Arc<Ed25519KeyPair>) -> Result<Arc<ServerConfig>> {
    let signer = DeviceKey(key);
    let spki = public_key_to_spki(&alg_id::ED25519, signer.0.public_key().as_ref());
    let cert = CertifiedKey::new(vec![CertificateDer::from(spki.as_ref().to_vec())], Arc::new(signer));
    let mut config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(Arc::new(cert))));
    config.send_tls13_tickets = 0;
    config.alpn_protocols = vec![PROTOCOL.to_vec()];
    Ok(Arc::new(config))
}

pub(super) struct Timed {
    socket: TcpStream,
    deadline: Instant,
    sent: u64,
    received: u64,
    meter: Option<Box<crate::state::traffic::Meter>>,
}
impl Timed {
    fn new(socket: TcpStream, deadline: Instant) -> Self {
        Self { socket, deadline, sent: 0, received: 0, meter: None }
    }

    // Begin only once the device has authenticated. Include its TLS
    // handshake, but never count the relay's own registration protocol.
    pub(super) fn measure(&mut self, state: &crate::state::State, target: &str, device: &str, relay: bool) {
        self.meter =
            Some(Box::new(crate::state::traffic::Meter::new(state, target, device, relay, self.sent, self.received)));
    }

    pub(super) fn launch(&mut self) {
        if let Some(meter) = &mut self.meter {
            meter.launch();
        }
    }

    pub(super) fn renew(&mut self) {
        self.deadline = Instant::now() + Duration::from_secs(30);
    }
    fn remaining(&self) -> io::Result<Duration> {
        // Round down to whole milliseconds. A time just short of a full
        // second can otherwise round up to an invalid timeval on Darwin.
        let ms = self.deadline.saturating_duration_since(Instant::now()).as_millis();
        if ms == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(Duration::from_millis(ms as u64))
    }
}
impl Read for Timed {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.socket
            .set_read_timeout(Some(self.remaining()?))
            .map_err(|e| io::Error::new(e.kind(), format!("peer read timeout: {e}")))?;
        let n = self.socket.read(b)?;
        if let Some(meter) = &mut self.meter {
            meter.bytes(0, n);
        } else {
            self.received = self.received.saturating_add(n as u64);
        }
        Ok(n)
    }
}
impl Write for Timed {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.socket
            .set_write_timeout(Some(self.remaining()?))
            .map_err(|e| io::Error::new(e.kind(), format!("peer write timeout: {e}")))?;
        let n = self.socket.write(b)?;
        if let Some(meter) = &mut self.meter {
            meter.bytes(n, 0);
        } else {
            self.sent = self.sent.saturating_add(n as u64);
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

pub(super) fn accept(
    socket: TcpStream,
    config: Arc<ServerConfig>,
    until: Instant,
) -> Result<(StreamOwned<ServerConnection, Timed>, String)> {
    // On BSD a connection can inherit the listener's nonblocking mode.
    socket.set_nonblocking(false)?;
    accept_io(Timed::new(socket, until), config)
}

pub(super) fn accept_io<T: Read + Write>(
    mut io: T,
    config: Arc<ServerConfig>,
) -> Result<(StreamOwned<ServerConnection, T>, String)> {
    let mut conn = ServerConnection::new(config)?;
    while conn.is_handshaking() {
        conn.complete_io(&mut io).context("peer TLS handshake")?;
    }
    ensure!(conn.alpn_protocol() == Some(PROTOCOL), "peer protocol mismatch");
    let session = hex(&conn.export_keying_material([0; 32], BINDING, None)?);
    Ok((StreamOwned::new(conn, io), session))
}

pub(super) fn connect(
    socket: TcpStream,
    device: &str,
    until: Instant,
) -> Result<(StreamOwned<ClientConnection, Timed>, String)> {
    let addr = ServerName::IpAddress(socket.peer_addr()?.ip().into());
    connect_io(Timed::new(socket, until), device, addr)
}

pub(super) fn connect_io<T: Read + Write>(
    mut io: T,
    device: &str,
    addr: ServerName<'static>,
) -> Result<(StreamOwned<ClientConnection, T>, String)> {
    let expected = Expected(public_key_to_spki(&alg_id::ED25519, verifying_key(device)?.as_bytes()));
    let mut config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(expected))
        .with_no_client_auth();
    config.alpn_protocols = vec![PROTOCOL.to_vec()];
    config.enable_sni = false;
    let mut conn = ClientConnection::new(Arc::new(config), addr)?;
    while conn.is_handshaking() {
        conn.complete_io(&mut io).context("peer TLS handshake")?;
    }
    ensure!(conn.alpn_protocol() == Some(PROTOCOL), "peer protocol mismatch");
    let session = hex(&conn.export_keying_material([0; 32], BINDING, None)?);
    Ok((StreamOwned::new(conn, io), session))
}
