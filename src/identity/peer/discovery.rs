//! Find one already-pinned worker on a local link. Discovery cannot
//! enrol a peer, open a channel, or carry a command. Never cache answers.
#[cfg(test)]
mod tests;

use super::*;
use ring::digest::{Context as Hash, SHA256};
use socket2::{Domain, Socket, Type};
use std::{
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    sync::atomic::{AtomicBool, Ordering},
};

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 88, 84);
const PORT: u16 = 45884;
const QUERY: &[u8; 8] = b"XTFIND01";
const REPLY: &[u8; 8] = b"XTHERE01";
const SIGN: &[u8] = b"crosstown/lan-address/v1\0";
const WINDOW: Duration = Duration::from_millis(420);
type Query = [u8; 112];
type Reply = [u8; 110];

#[derive(Clone, Copy)]
struct Link {
    local: Ipv4Addr,
    mask: Ipv4Addr,
}

impl Link {
    fn contains(self, ip: Ipv4Addr) -> bool {
        let mask = u32::from(self.mask);
        let addr = u32::from(ip);
        (ip.is_private() || ip.is_loopback())
            && ip.is_loopback() == self.local.is_loopback()
            && mask != 0
            && addr & mask == u32::from(self.local) & mask
            && (mask.count_ones() >= 31 || (addr & !mask != 0 && addr | mask != u32::MAX))
    }
}

// Use interface addresses instead of the default route. A VPN may own
// the latter. Loopback requires a deliberate request, including in tests.
fn links(only: Option<Ipv4Addr>) -> io::Result<Vec<Link>> {
    let mut first = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a linked list valid until freeifaddrs.
    // Copy only IPv4 addresses, retaining no pointers beyond this block.
    unsafe {
        if libc::getifaddrs(&mut first) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut links = Vec::new();
        let mut next = first;
        while !next.is_null() && links.len() < 16 {
            let row = &*next;
            next = row.ifa_next;
            let flags = row.ifa_flags as i32;
            if flags & libc::IFF_UP == 0
                || flags & libc::IFF_POINTOPOINT != 0
                || row.ifa_addr.is_null()
                || row.ifa_netmask.is_null()
                || (*row.ifa_addr).sa_family as i32 != libc::AF_INET
            {
                continue;
            }
            let address = |p: *const libc::sockaddr| {
                // Darwin can shorten a netmask by omitting trailing zero
                // octets. Read only the bytes present, without assuming
                // sockaddr_in alignment or a full struct for the mask.
                let start = std::mem::offset_of!(libc::sockaddr_in, sin_addr);
                #[cfg(target_os = "macos")]
                let len = usize::from((*p).sa_len).saturating_sub(start).min(4);
                #[cfg(not(target_os = "macos"))]
                let len = 4;
                let mut bytes = [0; 4];
                if len > 0 {
                    std::ptr::copy_nonoverlapping(p.cast::<u8>().add(start), bytes.as_mut_ptr(), len);
                }
                Ipv4Addr::from(bytes)
            };
            let local = address(row.ifa_addr);
            if only.is_some_and(|ip| ip != local)
                || !(local.is_private() && flags & libc::IFF_MULTICAST != 0 || local.is_loopback() && only.is_some())
            {
                continue;
            }
            links.push(Link { local, mask: address(row.ifa_netmask) });
        }
        libc::freeifaddrs(first);
        Ok(links)
    }
}

fn query(device: &str, target: &str, nonce: &[u8]) -> Query {
    let mut hash = Hash::new(&SHA256);
    hash.update(b"crosstown/lan-find/v1\0");
    hash.update(nonce);
    hash.update(device.as_bytes());
    hash.update(target.as_bytes());
    // Padding keeps a unicast response smaller than its query.
    let mut q = [0; 112];
    q[..8].copy_from_slice(QUERY);
    q[8..40].copy_from_slice(nonce);
    q[40..72].copy_from_slice(hash.finish().as_ref());
    q
}

fn answer(q: &Query, endpoint: SocketAddrV4, signer: &Ed25519KeyPair) -> Reply {
    let mut reply = [0; 110];
    reply[..8].copy_from_slice(REPLY);
    reply[8..40].copy_from_slice(&q[8..40]);
    reply[40..44].copy_from_slice(&endpoint.ip().octets());
    reply[44..46].copy_from_slice(&endpoint.port().to_be_bytes());
    let signature = signer.sign(&[SIGN, q, &reply[..46]].concat());
    reply[46..].copy_from_slice(signature.as_ref());
    reply
}

fn accept(bytes: &[u8], from: SocketAddr, link: Link, q: &Query, device: &str) -> Option<SocketAddr> {
    let SocketAddr::V4(from) = from else { return None };
    if bytes.len() != 110
        || &bytes[..8] != REPLY
        || bytes[8..40] != q[8..40]
        || bytes[40..44] != from.ip().octets()
        || !link.contains(*from.ip())
    {
        return None;
    }
    let port = u16::from_be_bytes([bytes[44], bytes[45]]);
    if port == 0 {
        return None;
    }
    verify(device, &[SIGN, q, &bytes[..46]].concat(), &hex(&bytes[46..])).ok()?;
    Some(SocketAddrV4::new(*from.ip(), port).into())
}

pub(super) struct Responder {
    rx: UdpSocket,
    tx: UdpSocket,
    link: Link,
    endpoint: SocketAddrV4,
    device: String,
    target: String,
}

impl Responder {
    pub(super) fn open(addr: SocketAddr, device: &str, target: &str) -> Result<Self> {
        let SocketAddr::V4(endpoint) = addr else { bail!("LAN discovery requires an IPv4 listener") };
        let ip = *endpoint.ip();
        let link = links(Some(ip))?.into_iter().next().context("need a private multicast interface for discovery")?;
        ensure!(endpoint.port() != 0 && link.contains(ip), "invalid discovery listener");
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
        sock.set_reuse_address(true)?;
        #[cfg(target_os = "macos")]
        sock.set_reuse_port(true)?;
        sock.bind(&SocketAddrV4::new(GROUP, PORT).into())?;
        sock.join_multicast_v4(&GROUP, &ip)?;
        sock.set_read_timeout(Some(Duration::from_millis(100)))?;
        let tx = UdpSocket::bind((ip, 0))?;
        tx.set_nonblocking(true)?;
        Ok(Self { rx: sock.into(), tx, link, endpoint, device: device.into(), target: target.into() })
    }

    fn serve(self, signer: &Ed25519KeyPair, done: &AtomicBool) {
        let mut buf = [0; 113];
        let mut start = Instant::now();
        let mut sent = 0;
        while !done.load(Ordering::Acquire) {
            let (n, from) = match self.rx.recv_from(&mut buf) {
                Ok(packet) => packet,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) => {
                    eprintln!("xtd: LAN discovery stopped. Direct connections remain available.");
                    return;
                }
            };
            let SocketAddr::V4(from) = from else { continue };
            if n != 112 || &buf[..8] != QUERY || !self.link.contains(*from.ip()) || from.port() == 0 {
                continue;
            }
            if start.elapsed() >= Duration::from_secs(1) {
                start = Instant::now();
                sent = 0;
            }
            if sent >= 256 {
                continue;
            }
            let q = query(&self.device, &self.target, &buf[8..40]);
            if buf[..n] == q {
                sent += 1;
                let _ = self.tx.send_to(&answer(&q, self.endpoint, signer), from);
            }
        }
    }
}

pub(super) fn while_serving<T>(
    responder: Option<Responder>,
    signer: &Ed25519KeyPair,
    run: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let Some(responder) = responder else { return run() };
    let done = AtomicBool::new(false);
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    thread::scope(|scope| {
        thread::Builder::new().spawn_scoped(scope, || responder.serve(signer, &done))?;
        let _stop = Stop(&done);
        run()
    })
}

fn sender(link: Link) -> io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    sock.bind(&SocketAddrV4::new(link.local, 0).into())?;
    sock.set_multicast_if_v4(&link.local)?;
    sock.set_multicast_ttl_v4(1)?;
    sock.set_nonblocking(true)?;
    Ok(sock.into())
}

pub(super) fn find(only: Option<Ipv4Addr>, device: &str, target: &str, until: Instant) -> Result<SocketAddr> {
    let end = until.min(Instant::now() + WINDOW);
    let q = query(device, target, &key::random()?);
    let sockets: Vec<_> = links(only)?.into_iter().filter_map(|link| Some((link, sender(link).ok()?))).collect();
    if sockets.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NetworkUnreachable,
            "no private IPv4 interface available for discovery",
        )
        .into());
    }
    let mut buf = [0; 111];
    let mut next = Instant::now();
    while Instant::now() < end {
        if Instant::now() >= next {
            next = Instant::now() + WINDOW / 2;
            for (_, sock) in &sockets {
                let _ = sock.send_to(&q, (GROUP, PORT));
            }
        }
        for (link, sock) in &sockets {
            for _ in 0..8 {
                let Ok((n, from)) = sock.recv_from(&mut buf) else { break };
                if let Some(addr) = accept(&buf[..n], from, *link, &q, device) {
                    return Ok(addr);
                }
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "paired worker did not answer LAN discovery").into())
}
