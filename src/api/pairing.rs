//! The joining browser owns one listener. Its code is delivered only to
//! the initial POST, never to a snapshot or another console session.
use super::{Server, error, response};
use crate::identity::{self, pair, peer};
use anyhow::Result;
use serde::Deserialize;
use serde_json::json;
use std::{
    io::Write,
    net::{SocketAddr, TcpStream},
    os::fd::AsRawFd,
};
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Init { confirm: bool },
    Check { address: SocketAddr, device: String, admin: String, revision: String, target: Option<String> },
    Listen { address: SocketAddr },
    Approve { address: SocketAddr, admin: String, code: String },
}

fn cancellation(socket: &TcpStream) -> Result<pair::Cancel> {
    let stream = socket.try_clone()?;
    Ok(Box::new(move || {
        // This single-request connection has consumed its entire body.
        // EOF, an error or unexpected extra data ends the attempt.
        let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one live descriptor and one writable pollfd, never retained.
        let n = unsafe { libc::poll(&mut fd, 1, 0) };
        n > 0 || (n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted)
    }))
}

impl Server {
    fn refresh_devices(&self) {
        if let Ok(mut cache) = self.cached.lock() {
            *cache = None;
        }
    }

    pub(super) fn pair(&self, socket: &mut TcpStream, body: &[u8]) -> Result<()> {
        let (Some(vault), Some(state)) = (&self.pairing, &self.state) else { return error(socket, "403 Forbidden") };
        let Ok(request) = serde_json::from_slice::<Request>(body) else { return error(socket, "400 Bad Request") };
        let Ok(mut vault) = vault.try_lock() else { return error(socket, "409 Conflict") };
        match request {
            Request::Check { address, device, admin, revision, target } => {
                if !peer::private(address)
                    || address.port() == 0
                    || identity::verifying_key(&device).is_err()
                    || identity::verifying_key(&admin).is_err()
                    || target.as_ref().is_some_and(|n| !crate::config::valid_name(n))
                {
                    return error(socket, "400 Bad Request");
                }
                let outcome = vault.check_peer(state, &admin, &revision, address, device, target);
                self.refresh_devices();
                let Ok(result) = outcome else { return error(socket, "409 Conflict") };
                response(socket, "200 OK", "application/json", Some(&result.to_string()))
            }
            Request::Init { confirm: true } => {
                if vault.initialize(state).is_err() {
                    return error(socket, "409 Conflict");
                }
                self.refresh_devices();
                let roster = identity::Authority::open(state)?.device_status();
                let result = json!({"state":"created","device":roster["device"],"admin":roster["admin"]});
                response(socket, "200 OK", "application/json", Some(&result.to_string()))
            }
            Request::Init { confirm: false } => error(socket, "400 Bad Request"),
            Request::Listen { address } => {
                if !pair::local(address) {
                    return error(socket, "400 Bad Request");
                }
                let cancelled = cancellation(socket)?;
                let Ok(incoming) = vault.listen(state, address) else { return error(socket, "409 Conflict") };
                response(socket, "200 OK", "text/event-stream", None)?;
                // Only hex, numeric addresses and integers are interpolated here.
                writeln!(
                    socket,
                    "event: listening\ndata: {{\"address\":\"{}\",\"code\":\"{}\",\"device\":\"{}\",\"expires_in\":{}}}\n",
                    incoming.address()?,
                    incoming.display_code().as_str(),
                    incoming.public_key(),
                    incoming.expires_in()
                )?;
                socket.flush()?;
                let result = incoming.wait(state, cancelled);
                self.refresh_devices();
                match result {
                    Ok((device, admin)) => {
                        let receipt = json!({"state":"paired","device":device,"admin":admin});
                        writeln!(socket, "event: paired\ndata: {receipt}\n")?;
                    }
                    Err(_) => writeln!(socket, "event: failed\ndata: {{\"state\":\"failed\"}}\n")?,
                }
                Ok(())
            }
            Request::Approve { address, admin, code } => {
                let mut password = Zeroizing::new(code);
                password.retain(|c| !matches!(c, ' ' | '-'));
                password.make_ascii_lowercase();
                if password.len() != 10
                    || !password.bytes().all(|b| b.is_ascii_hexdigit())
                    || identity::verifying_key(&admin).is_err()
                    || !pair::local(address)
                    || address.port() == 0
                {
                    return error(socket, "400 Bad Request");
                }
                let outcome = vault.authorize(state, address, Some(&admin), || Ok(password), cancellation(socket)?);
                self.refresh_devices();
                let Ok(device) = outcome else { return error(socket, "409 Conflict") };
                let receipt = json!({"state":"approved","device":device,"admin":admin});
                response(socket, "200 OK", "application/json", Some(&receipt.to_string()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::session, cli::Ui, state::State};
    use serde_json::Value;
    use std::{
        io::{BufRead, BufReader, Read},
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    struct Fixture {
        _root: tempfile::TempDir,
        server: Arc<Server>,
        socket: TcpListener,
    }
    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let state = State::at(root.path().join("state")).unwrap();
            let socket = TcpListener::bind("127.0.0.1:0").unwrap();
            let (mut server, _) = session(
                socket.local_addr().unwrap().to_string(),
                Some(state),
                &Ui { pairing: true, ..Default::default() },
            )
            .unwrap();
            server.pairing = Some(Mutex::new(pair::Vault::Memory(Default::default())));
            Self { _root: root, server: Arc::new(server), socket }
        }
        fn state(&self) -> &State {
            self.server.state.as_ref().unwrap()
        }
        fn roster(&self) -> Value {
            identity::Authority::open(self.state()).unwrap().device_status()
        }
        fn request(&self, body: Value) -> (u16, BufReader<TcpStream>) {
            let body = body.to_string();
            let mut client = TcpStream::connect(&self.server.host).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let peer = self.socket.accept().unwrap().0;
            let server = self.server.clone();
            thread::spawn(move || {
                let _ = server.handle(peer);
            });
            write!(client,"POST /v1/pairing HTTP/1.1\r\nHost: {0}\r\nOrigin: http://{0}\r\nAuthorization: {1}\r\nContent-Type: application/json\r\nContent-Length: {2}\r\n\r\n{body}",self.server.host,self.server.auth,body.len()).unwrap();
            let mut input = BufReader::new(client);
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
            loop {
                line.clear();
                assert!(input.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            (status, input)
        }
        fn post(&self, body: Value, status: u16) -> String {
            let (code, mut stream) = self.request(body);
            assert_eq!(code, status);
            let mut text = String::new();
            stream.read_to_string(&mut text).unwrap();
            text
        }
        fn listen(&self) -> (Value, BufReader<TcpStream>) {
            let (code, mut stream) = self.request(json!({"action":"listen","address":"127.0.0.1:0"}));
            assert_eq!(code, 200);
            let ticket = event(&mut stream, "listening");
            assert_eq!(ticket["expires_in"], 120);
            (ticket, stream)
        }
        fn idle(&self) {
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                if self.server.pairing.as_ref().unwrap().try_lock().is_ok() {
                    break;
                }
                assert!(Instant::now() < until, "listener still held");
                thread::yield_now();
            }
        }
    }
    fn event(stream: &mut BufReader<TcpStream>, name: &str) -> Value {
        let mut line = String::new();
        stream.read_line(&mut line).unwrap();
        assert_eq!(line, format!("event: {name}\n"));
        line.clear();
        stream.read_line(&mut line).unwrap();
        let value = serde_json::from_str(line.strip_prefix("data: ").unwrap()).unwrap();
        line.clear();
        stream.read_line(&mut line).unwrap();
        assert_eq!(line, "\n");
        value
    }

    #[test]
    fn paired_consoles_reject_wrong_code_then_confirm_same_keys_and_roster() {
        let admin = Fixture::new();
        let joining = Fixture::new();
        admin.post(json!({"action":"init","confirm":true}), 200);
        let trusted = admin.roster();
        admin.post(json!({"action":"init","confirm":true}), 409);
        let (ticket, mut stream) = joining.listen();
        joining.post(json!({"action":"init","confirm":true}), 409);
        let bad = if ticket["code"] == "00000-00000" { "11111-11111" } else { "00000-00000" };
        let reject = admin
            .post(json!({"action":"approve","address":ticket["address"],"admin":trusted["admin"],"code":bad}), 409);
        assert!(!reject.contains(bad));
        assert_eq!(event(&mut stream, "failed"), json!({"state":"failed"}));
        assert_eq!(admin.roster(), trusted);
        assert_eq!(joining.roster(), json!({"status":"local"}));
        joining.idle();
        let (again, mut stream) = joining.listen();
        assert_eq!(ticket["device"], again["device"]);
        assert_ne!(ticket["code"], again["code"]);
        let request =
            json!({"action":"approve","address":again["address"],"admin":trusted["admin"],"code":again["code"]});
        let mut stale = request.clone();
        stale["admin"] = trusted["device"].clone();
        admin.post(stale, 409);
        let result = admin.post(request.clone(), 200);
        let paired = event(&mut stream, "paired");
        assert_eq!(paired["device"], again["device"]);
        assert_eq!(paired["admin"], trusted["admin"]);
        assert_eq!(serde_json::from_str::<Value>(&result).unwrap()["device"], paired["device"]);
        assert!(!result.contains(again["code"].as_str().unwrap()));
        assert_eq!(admin.roster()["revision"], "2");
        for (address, revision, device, expected) in [
            ("0.0.0.0:1234", "2", &paired["device"], 400),
            ("127.0.0.1:0", "2", &paired["device"], 400),
            ("127.0.0.1:1234", "1", &paired["device"], 409),
            ("127.0.0.1:1234", "2", &trusted["device"], 409),
        ] {
            admin.post(json!({"action":"check","address":address,"revision":revision,"device":device,"admin":trusted["admin"]}),expected);
        }
        assert_eq!(joining.roster()["devices"], admin.roster()["devices"]);
        assert_eq!(joining.roster()["status"], "trusted");
        admin.post(request, 409);
        assert_eq!(admin.roster()["revision"], "2");
    }

    #[test]
    fn disconnect_closes_both_waiting_and_mid_exchange_listeners_and_releases_daemon_lock() {
        let joining = Fixture::new();
        for accepted in [false, true] {
            let (ticket, stream) = joining.listen();
            let address = ticket["address"].as_str().unwrap();
            let mut peer = accepted.then(|| TcpStream::connect(address).unwrap());
            if let Some(socket) = &mut peer {
                socket.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
                let mut header = [0; 4];
                socket.read_exact(&mut header).unwrap();
            }
            assert!(joining.state().try_lock("daemon.lock").unwrap().is_none());
            drop(stream);
            joining.idle();
            assert!(TcpStream::connect(address).is_err());
            assert!(joining.state().try_lock("daemon.lock").unwrap().is_some());
            assert!(joining.state().try_lock("identity.lock").unwrap().is_some());
            assert_eq!(joining.roster()["status"], "local");
        }
    }

    #[test]
    fn pairing_is_explicit_bounded_and_does_not_interrupt_an_active_daemon() {
        let f = Fixture::new();
        let guard = f.state().try_lock("daemon.lock").unwrap().unwrap();
        f.post(json!({"action":"listen","address":"127.0.0.1:0"}), 409);
        f.post(json!({"action":"init","confirm":true}), 409);
        drop(guard);
        for invalid in [
            json!({"action":"init","confirm":false}),
            json!({"action":"init","confirm":true,"key":"bad"}),
            json!({"action":"listen","address":"0.0.0.0:0"}),
            json!({"action":"listen","address":"192.0.2.1:20000"}),
            json!({"action":"approve","address":"[::1]:0","admin":"bad","code":"fffff-fffff"}),
        ] {
            f.post(invalid, 400);
        }
        assert_eq!(f.roster()["status"], "local");
        assert!(!f.state().root.join("pending-device.json").exists());
        let mut guard = f.server.pairing.as_ref().unwrap().lock().unwrap();
        let pair::Vault::Memory(keys) = &mut *guard else { panic!() };
        assert!(keys.is_empty());
    }

    // Opt-in browser trial. Run in this unit-test binary so both consoles
    // use memory-only keys. No alternate vault is compiled into xt.
    #[test]
    #[ignore = "requires optional Node, Playwright and Chromium"]
    fn browser_device_pairing() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let cfg = std::env::var_os("XT_CONFIG").expect("set XT_CONFIG to a fresh temporary path");
        let cfg = std::path::Path::new(&cfg);
        assert!(cfg.is_absolute() && !cfg.exists() && cfg.file_name().unwrap() == "pairing-empty.toml");
        let admin = Fixture::new();
        let joining = Fixture::new();
        let stop = AtomicBool::new(false);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        thread::scope(|scope| {
            let mut links = vec![];
            for f in [&admin, &joining] {
                f.socket.set_nonblocking(true).unwrap();
                links.push(format!("http://{}/#{}", f.server.host, f.server.auth.strip_prefix("Bearer ").unwrap()));
                let stop = &stop;
                scope.spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        match f.socket.accept() {
                            Ok((peer, _)) => {
                                let server = f.server.clone();
                                thread::spawn(move || {
                                    let _ = server.handle(peer);
                                });
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(10))
                            }
                            Err(e) => panic!("{e}"),
                        }
                    }
                });
            }
            links.push(listener.local_addr().unwrap().to_string());
            scope.spawn(|| {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            let vault = admin.server.pairing.as_ref().unwrap().lock().unwrap();
                            let _ = peer::test_peer(admin.state(), &vault, socket);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10))
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            });
            let input = serde_json::to_vec(&links).unwrap();
            let outcome = crate::proc::output(
                std::process::Command::new("node").arg("tests/standalone-pairing.mjs"),
                Some(&input),
                Some(Instant::now() + Duration::from_secs(90)),
                true,
            );
            stop.store(true, Ordering::Release);
            let out = outcome.unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        });
        assert_eq!(admin.roster()["revision"], "2");
        assert_eq!(admin.roster()["devices"], joining.roster()["devices"]);
    }
}
