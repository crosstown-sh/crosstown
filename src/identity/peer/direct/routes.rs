//! An ordered list of private routes to one worker. Only discovery
//! and TCP establishment may advance to the next address. Authentication, policy
//! and command delivery happen once outside this loop.
use super::*;

use std::net::Ipv4Addr;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Route {
    Fixed(SocketAddr, bool),
    Discover(Option<Ipv4Addr>),
}

impl Route {
    pub(super) fn relay(&self) -> bool {
        matches!(self, Self::Fixed(_, true))
    }

    pub(super) fn discovered(&self) -> bool {
        matches!(self, Self::Discover(_))
    }
}

fn route(host: &str) -> Result<Route> {
    if host == "discover" {
        return Ok(Route::Discover(None));
    }
    if let Some(ip) = host.strip_prefix("discover://") {
        let local: Ipv4Addr = ip.parse().context("expected a private IPv4 interface address")?;
        ensure!(local.is_private() || local.is_loopback(), "discovery needs a private IPv4 interface");
        return Ok(Route::Discover(Some(local)));
    }
    let (addr, relay) = address(host)?;
    Ok(Route::Fixed(addr, relay))
}
const MAX_ROUTES: usize = 4;

pub(super) fn configured(target: &Target) -> Result<Vec<&str>> {
    let mut hosts = vec![target.host.as_deref().context("missing peer host")?];
    if let Some(extra) = &target.fallbacks {
        ensure!(!extra.is_empty(), "provide at least one fallback address");
        hosts.extend(extra.iter().map(String::as_str));
    }
    parse(hosts.iter().copied())?;
    Ok(hosts)
}

pub(super) fn parse<'a>(hosts: impl Iterator<Item = &'a str>) -> Result<Vec<Route>> {
    let mut routes: Vec<Route> = Vec::new();
    for host in hosts {
        ensure!(routes.len() < MAX_ROUTES, "use at most three worker fallbacks");
        ensure!(!routes.last().is_some_and(Route::relay), "a relay must be the final worker address");
        let route = route(host)?;
        let duplicate = routes.iter().any(|r| match (r, &route) {
            (Route::Fixed(a, _), Route::Fixed(b, _)) => a == b,
            (Route::Discover(_), Route::Discover(_)) => true,
            _ => false,
        });
        ensure!(!duplicate, "duplicate worker address or discovery rule");
        routes.push(route);
    }
    ensure!(!routes.is_empty(), "missing worker address");
    Ok(routes)
}

pub(super) fn dial(routes: &[Route], device: &str, target: &str, until: Instant) -> Result<(TcpStream, usize)> {
    for (index, route) in routes.iter().enumerate() {
        let last = index + 1 == routes.len();
        let end = if last { until } else { until.min(Instant::now() + Duration::from_millis(650)) };
        let addr = match route {
            Route::Fixed(addr, _) => *addr,
            Route::Discover(only) => match discovery::find(*only, device, target, end) {
                Ok(addr) => addr,
                Err(_) if !last => continue,
                Err(err) => return Err(err),
            },
        };
        let Some(wait) = end.checked_duration_since(Instant::now()) else {
            if !last {
                continue;
            }
            bail!("peer timeout");
        };
        match TcpStream::connect_timeout(&addr, wait) {
            Ok(socket) => return Ok((socket, index)),
            Err(err)
                if !last
                    && matches!(
                        err.kind(),
                        io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::NetworkUnreachable
                            | io::ErrorKind::HostUnreachable
                            | io::ErrorKind::AddrNotAvailable
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) =>
            {
                continue;
            }
            Err(err) => return Err(err.into()),
        }
    }
    bail!("missing worker address")
}

// Only the transport process holding the authenticated launch channel
// knows which address worked. Capture the selection before confirming it.
pub(super) fn record(state: &State, channel: &Channel, index: usize, routes: &[Route]) -> Result<bool> {
    let [op, _, _, slot, run] = channel.args.as_slice() else { return Ok(false) };
    if !matches!(op.as_str(), "run" | "offer" | "run-container" | "run-vm" | "terminal") {
        return Ok(false);
    }
    let route = &routes[index];
    if routes.len() == 1 && !route.discovered() {
        return Ok(true);
    }
    ensure!(name(run), "invalid launch id");
    crate::state::ssh::LaunchRoute {
        target: channel.target.clone(),
        slot: slot.parse()?,
        index,
        relay: route.relay(),
        discovered: route.discovered(),
    }
    .save(state, run)?;
    Ok(true)
}
