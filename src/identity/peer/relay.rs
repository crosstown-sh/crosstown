//! A private meeting point for one pinned worker. It never dials, terminates
//! TLS or sees an xt command. Registration proves possession of the worker
//! key. The ordinary peer handshake still authenticates both ends of each job.
#[cfg(test)]
mod tests;

use super::*;
use std::{
    collections::VecDeque,
    net::IpAddr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream as Socket,
    sync::Notify,
    time::timeout,
};

const REGISTER: &[u8; 4] = b"XTW1";
const REQUEST: &[u8; 4] = b"XTC1";
const IDLE: Duration = Duration::from_secs(45);
const WAIT: Duration = Duration::from_secs(4);
const SPARES: usize = 4;

#[derive(clap::Parser)]
#[command(name = "xtd relay", about = "Match private outbound connections for one pinned paired worker")]
struct Options {
    /// Specific private or loopback address and port
    #[arg(long)]
    listen: SocketAddr,
    /// Exact public device key of the worker
    #[arg(long)]
    worker_device: String,
    /// Private source IP of an allowed client. Repeat for more callers
    #[arg(long, required = true)]
    allow_from: Vec<IpAddr>,
}

impl Options {
    fn validate(&self) -> Result<()> {
        ensure!(private(self.listen), "bind a specific private or loopback address");
        verifying_key(&self.worker_device)?;
        ensure!(
            !self.allow_from.is_empty() && self.allow_from.iter().all(|ip| private((*ip, 1).into())),
            "allow specific private client addresses only"
        );
        Ok(())
    }
}

pub(crate) fn serve() -> Result<i32> {
    use clap::Parser;
    let options = Options::parse_from(std::env::args_os().skip(1));
    ensure!(!agent::present(), "agent credentials cannot serve a relay");
    options.validate()?;
    let signals = Signals::install()?;
    let listener = TcpListener::bind(options.listen)?;
    println!("relay://{} {}", listener.local_addr()?, options.worker_device);
    listen(listener, options, || signals.stop().is_some())?;
    Ok(0)
}

fn challenge(nonce: &[u8; 32]) -> Vec<u8> {
    [b"crosstown/relay-worker/v1\0".as_slice(), nonce].concat()
}

#[derive(Default)]
struct Traffic {
    up: AtomicU64,
    down: AtomicU64,
}

struct Hub {
    options: Options,
    waiting: Mutex<VecDeque<(Socket, Instant)>>,
    arrival: Notify,
    traffic: Traffic,
}

async fn forward(
    mut reader: tokio::net::tcp::ReadHalf<'_>,
    mut writer: tokio::net::tcp::WriteHalf<'_>,
    bytes: &AtomicU64,
) -> Result<()> {
    let mut buf = vec![0; 32768];
    loop {
        let n = timeout(IDLE, reader.read(&mut buf)).await??;
        if n == 0 {
            writer.shutdown().await?;
            return Ok(());
        }
        timeout(IDLE, writer.write_all(&buf[..n])).await??;
        bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
}

impl Hub {
    async fn admit(&self, socket: &mut Socket) -> Result<bool> {
        let mut role = [0; 4];
        socket.read_exact(&mut role).await?;
        if &role == REGISTER {
            let nonce = key::random()?;
            socket.write_all(&nonce).await?;
            let mut proof = [0; 64];
            socket.read_exact(&mut proof).await?;
            verify(&self.options.worker_device, &challenge(&nonce), &hex(&proof))?;
            Ok(true)
        } else {
            ensure!(&role == REQUEST && self.options.allow_from.contains(&socket.peer_addr()?.ip()), "unknown client");
            let mut key = [0; 32];
            socket.read_exact(&mut key).await?;
            ensure!(hex(&key) == self.options.worker_device, "wrong worker");
            Ok(false)
        }
    }

    async fn next_caller(&self) -> Socket {
        loop {
            let ready = self.arrival.notified();
            while let Some((caller, until)) = self.waiting.lock().unwrap().pop_front() {
                if until > Instant::now()
                    && matches!(caller.try_read(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
                {
                    return caller;
                }
            }
            ready.await;
        }
    }

    async fn connection(&self, mut socket: Socket) -> Result<()> {
        socket.set_nodelay(true)?;
        if !timeout(WAIT, self.admit(&mut socket)).await?? {
            let mut queue = self.waiting.lock().unwrap();
            ensure!(queue.len() < MAX_CHANNELS, "relay busy");
            queue.push_back((socket, Instant::now() + WAIT));
            self.arrival.notify_one();
            return Ok(());
        }
        let mut caller = tokio::select! {
            _ = socket.read_u8() => bail!("worker disconnected or sent early data"),
            result = timeout(IDLE, self.next_caller()) => result?,
        };
        // Do not announce a pair until the outbound worker has confirmed.
        // On any failure discard both sockets, never replay a stream.
        timeout(WAIT, async {
            socket.write_all(b"+").await?;
            ensure!(socket.read_u8().await? == b'+', "worker unavailable");
            caller.write_all(b"+").await?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let (cr, cw) = caller.split();
        let (wr, ww) = socket.split();
        tokio::try_join!(forward(cr, ww, &self.traffic.up), forward(wr, cw, &self.traffic.down))?;
        Ok(())
    }
}

fn listen(listener: TcpListener, options: Options, stopping: impl Fn() -> bool) -> Result<()> {
    listener.set_nonblocking(true)?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let hub = Arc::new(Hub {
            options, waiting: Mutex::default(), arrival: Notify::new(), traffic: Traffic::default()
        });
        let mut tasks = tokio::task::JoinSet::new();
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let mut last = (0, 0);
        let mut report = Instant::now();
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    // Expire pending callers even when no worker is online.
                    let now = Instant::now();
                    hub.waiting.lock().unwrap().retain(|(_, until)| *until > now);
                    let stop = stopping();
                    if stop || report.elapsed() >= Duration::from_secs(10) {
                        let totals = (hub.traffic.up.load(Ordering::Relaxed), hub.traffic.down.load(Ordering::Relaxed));
                        if totals != last {
                            eprintln!("xtd relay: {} bytes to worker, {} bytes to callers (total)",totals.0,totals.1);
                            last = totals;
                        }
                        report = Instant::now();
                    }
                    if stop { return Ok(()); }
                }
                _ = tasks.join_next(), if !tasks.is_empty() => (),
                pair = listener.accept(), if tasks.len() + hub.waiting.lock().unwrap().len() < MAX_CHANNELS + MAX_CLIENTS + SPARES => {
                    let (socket, addr) = pair?;
                    if private(addr) {
                        let hub = hub.clone();
                        tasks.spawn(async move { let _ = hub.connection(socket).await; });
                    }
                }
            }
        }
    })
}

pub(super) fn join(socket: &mut TcpStream, device: &str, until: Instant) -> Result<()> {
    let remaining = || until.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()).context("relay timeout");
    socket.set_write_timeout(Some(remaining()?))?;
    socket.write_all(REQUEST)?;
    socket.write_all(&super::super::decode::<32>(device)?)?;
    socket.set_read_timeout(Some(remaining()?.min(WAIT + Duration::from_secs(1))))?;
    let mut status = [0];
    socket.read_exact(&mut status)?;
    ensure!(&status == b"+", "worker not ready");
    Ok(())
}

fn register(addr: SocketAddr, signer: &Ed25519KeyPair, stop: &AtomicBool) -> Result<TcpStream> {
    let mut socket = TcpStream::connect_timeout(&addr, WAIT)?;
    socket.set_nodelay(true)?;
    socket.set_write_timeout(Some(WAIT))?;
    socket.set_read_timeout(Some(WAIT))?;
    socket.write_all(REGISTER)?;
    let mut nonce = [0; 32];
    socket.read_exact(&mut nonce)?;
    socket.write_all(signer.sign(&challenge(&nonce)).as_ref())?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    let mut status = [0];
    let until = Instant::now() + IDLE + WAIT;
    while !stop.load(Ordering::Acquire) && Instant::now() < until {
        match socket.read_exact(&mut status) {
            Ok(()) if &status == b"+" => return Ok(socket),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => (),
            _ => break,
        }
    }
    bail!("registration ended")
}

pub(super) fn offer(
    server: &Server,
    signer: &Ed25519KeyPair,
    addr: SocketAddr,
    listener: Option<TcpListener>,
    stopping: impl Fn() -> bool,
) -> Result<()> {
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        // A fixed set of idle outbound sockets. Reconnect only the unused
        // registrations. A matched socket belongs to exactly one peer request.
        let (tx, rx) = std::sync::mpsc::sync_channel(SPARES);
        let result = (|| -> Result<()> {
            for _ in 0..SPARES {
                let tx = tx.clone();
                let stop = &stop;
                thread::Builder::new().spawn_scoped(scope, move || {
                    let mut backoff = 1;
                    while !stop.load(Ordering::Acquire) {
                        let started = Instant::now();
                        match register(addr, signer, stop) {
                            Ok(socket) => {
                                if tx.send(socket).is_err() {
                                    break;
                                }
                                backoff = 1;
                            }
                            Err(_) => {
                                if started.elapsed() >= IDLE {
                                    backoff = 1;
                                    continue;
                                }
                                for _ in 0..backoff {
                                    if stop.load(Ordering::Acquire) {
                                        return;
                                    }
                                    thread::sleep(Duration::from_millis(200));
                                }
                                backoff = (backoff * 2).min(50);
                            }
                        }
                    }
                })?;
            }
            drop(tx);
            server.listen(listener, Some(&rx), stopping)
        })();
        stop.store(true, Ordering::Release);
        drop(rx);
        result
    })
}
