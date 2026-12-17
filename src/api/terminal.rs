//! One stream owns the attachment. Input is delivered once, in sequence.
//! Every reconnect gets a fresh attachment ID and replays only output.
use super::{Server, error, response};
use crate::{
    config::Config,
    identity, kind, lease, signals,
    state::{State, request},
    terminal::Attachment,
};
use anyhow::{Context, Result, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{Read, Seek, Write},
    net::TcpStream,
    sync::{
        Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Packet {
    sequence: u64,
    action: Action,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Action {
    Input { data: String },
    Resize { rows: u16, columns: u16 },
    Detach { detach: bool },
}

impl Action {
    fn valid(&self) -> bool {
        match self {
            Self::Input { data } => {
                data.len() <= 5464
                    && kind::base64_decode(data)
                        .is_some_and(|b| (1..=4096).contains(&b.len()) && kind::base64_encode(&b) == *data)
            }
            Self::Resize { rows, columns } => (1..=1000).contains(rows) && (1..=1000).contains(columns),
            Self::Detach { detach } => *detach,
        }
    }
    fn deliver(self, attachment: &mut Attachment) -> Result<bool> {
        match self {
            Self::Input { data } => attachment.send(&kind::base64_decode(&data).context("invalid input")?)?,
            Self::Resize { rows, columns } => {
                let [a, b] = rows.to_be_bytes();
                let [c, d] = columns.to_be_bytes();
                attachment.size([a, b, c, d])?;
            }
            Self::Detach { .. } => {
                attachment.detach()?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

type Delivery = (Packet, SyncSender<bool>);
#[derive(Default)]
pub(super) struct Terminals(Mutex<BTreeMap<String, SyncSender<Delivery>>>);

impl Server {
    pub(super) fn attach(&self, mut socket: TcpStream, id: &str, restore: Option<u64>) -> Result<()> {
        let Some(state) = self.state.as_ref().filter(|_| self.submit) else {
            return error(&mut socket, "403 Forbidden");
        };
        if !lease::is_id(id) {
            return error(&mut socket, "404 Not Found");
        }
        let Ok(cfg) = Config::load() else { return error(&mut socket, "503 Service Unavailable") };
        let Ok((run, attachment)) = lease::attach_browser(&cfg, state, id) else {
            return error(&mut socket, "409 Conflict");
        };
        let mut bytes = [0u8; 16];
        SystemRandom::new().fill(&mut bytes).map_err(|_| anyhow::anyhow!("no attachment entropy"))?;
        let key = identity::hex(&bytes);
        let (send, recv) = mpsc::sync_channel(1);
        {
            let mut open = self.terminals.0.lock().ok().context("terminal list unavailable")?;
            if open.len() >= 8 || open.contains_key(&key) {
                return error(&mut socket, "429 Too Many Requests");
            }
            open.insert(key.clone(), send);
        }
        let result = follow(state, &mut socket, &key, &run, attachment, recv, restore);
        if let Ok(mut open) = self.terminals.0.lock() {
            open.remove(&key);
        }
        result
    }

    pub(super) fn input(&self, socket: &mut TcpStream, id: &str, body: &[u8]) -> Result<()> {
        if !self.submit {
            return error(socket, "403 Forbidden");
        }
        if !request::valid(id) {
            return error(socket, "404 Not Found");
        }
        let Ok(packet) = serde_json::from_slice::<Packet>(body) else { return error(socket, "400 Bad Request") };
        let sequence = packet.sequence;
        if sequence == 0 || !packet.action.valid() {
            return error(socket, "400 Bad Request");
        }
        let send = self.terminals.0.lock().ok().and_then(|a| a.get(id).cloned());
        let Some(send) = send else { return error(socket, "409 Conflict") };
        let (ack, reply) = mpsc::sync_channel(1);
        if send.try_send((packet, ack)).is_err() {
            return error(socket, "409 Conflict");
        }
        match reply.recv_timeout(Duration::from_secs(6)) {
            Ok(true) => response(
                socket,
                "200 OK",
                "application/json",
                Some(&json!({"version":1,"sequence":sequence}).to_string()),
            ),
            Ok(false) => error(socket, "409 Conflict"),
            Err(_) => error(socket, "503 Service Unavailable"),
        }
    }
}

fn event(socket: &mut TcpStream, kind: &str, body: Value) -> Result<()> {
    write!(socket, "event: {kind}\ndata: {body}\n\n")?;
    Ok(())
}

// Withhold the keyboard key until the client has received the complete
// history prefix. A busy PTY may keep appending while we read that prefix.
// Resume ordinary following at the exact same file cursor, even mid-escape.
fn replay(socket: &mut TcpStream, run: &str, attachment: &mut Attachment, start: u64) -> Result<()> {
    let end = attachment.log.metadata()?.len();
    let sizes = attachment.sizes(end);
    let start = if start <= end && attachment.changed_from.is_none_or(|offset| offset >= start) { start } else { 0 };
    attachment.log.seek(std::io::SeekFrom::Start(start))?;
    event(socket, "restoring", json!({"version":1,"run":run,"offset":start,"length":end}))?;
    let mut offset = start;
    let mut bytes = [0; 32768];
    for (boundary, rows, columns) in sizes.into_iter().chain([(end, 0, 0)]) {
        // A different client can resize at the checkpoint without printing.
        if boundary < start {
            continue;
        }
        while offset < boundary {
            ensure!(!signals::stopping(), "stopping terminal restore");
            let n = (boundary - offset).min(bytes.len() as u64) as usize;
            attachment.log.read_exact(&mut bytes[..n])?;
            event(socket, "output", json!({"offset":offset,"data":kind::base64_encode(&bytes[..n])}))?;
            offset += n as u64;
        }
        if rows != 0 {
            event(socket, "geometry", json!({"offset":offset,"rows":rows,"columns":columns}))?;
        }
    }
    Ok(())
}

fn follow(
    state: &State,
    socket: &mut TcpStream,
    key: &str,
    run: &str,
    mut attachment: Attachment,
    recv: Receiver<Delivery>,
    restore: Option<u64>,
) -> Result<()> {
    response(socket, "200 OK", "text/event-stream", None)?;
    if let Some(start) = restore {
        replay(socket, run, &mut attachment, start)?;
    }
    let mut offset = attachment.log.stream_position()?;
    event(socket, "attached", json!({"version":1,"attachment":key,"run":run,"offset":offset}))?;
    let mut next = 1;
    let mut last = Instant::now();
    let mut bytes = [0; 32768];
    while !signals::stopping() {
        let meta = state.read_meta(run)?;
        let n = attachment.log.read(&mut bytes)?;
        if n > 0 {
            event(socket, "output", json!({"offset":offset,"data":kind::base64_encode(&bytes[..n])}))?;
            offset += n as u64;
            last = Instant::now();
        } else if last.elapsed() >= Duration::from_secs(1) {
            socket.write_all(b": heartbeat\n\n")?;
            last = Instant::now();
        }
        if !meta.is_live() {
            if n > 0 {
                continue;
            }
            return event(socket, "ended", json!({"state":meta.state,"exit":meta.exit}));
        }
        ensure!(state.owner_alive(run), "terminal owner gone");
        attachment.check()?;
        let wait = if n == 0 { Duration::from_millis(50) } else { Duration::ZERO };
        match recv.recv_timeout(wait) {
            Ok((packet, ack)) => {
                if packet.sequence != next {
                    let _ = ack.send(false);
                    continue;
                }
                // An ambiguous write closes the stream. A new attachment
                // cannot accept any input from this generation.
                let detached = packet.action.deliver(&mut attachment)?;
                next += 1;
                if detached {
                    drop(attachment);
                    let _ = ack.send(true);
                    return event(socket, "detached", json!({"offset":offset}));
                }
                let _ = ack.send(true);
            }
            Err(RecvTimeoutError::Timeout) => (),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires a loopback listener for the terminal event stream"]
fn paired_keyboard_repairs_a_stale_browser_checkpoint() -> Result<()> {
    use crate::terminal::Keyboard;
    use std::{fs, net::TcpListener, process::Command};
    let tmp = tempfile::tempdir()?;
    let state = State::at(tmp.path().join("state"))?;
    let (run, _owner) = state.reserve_run()?;
    fs::write(state.log_path(&run), b"abcdef")?;
    let frame = tmp.path().join("worker-reply");
    // Two windows at the very same byte position. No output or input
    // belongs to this channel, including when the local mirror was stale.
    let sizes = b"\0\0\0\0\0\0\0\x02\0\x09\0\x24\0\0\0\0\0\0\0\x02\0\x0c\0\x38";
    fs::write(&frame, [b"XTS1\0\0\0\0\0\0\0\x06\0\0\0\x02".as_slice(), sizes.as_slice()].concat())?;
    let mut command = Command::new("/bin/sh");
    command.args(["-c", r#"/bin/cat "$1"; /bin/cat >/dev/null"#, "worker"]).arg(frame);
    let mut attachment = Attachment::open(&state, &run, false, Some(Keyboard { command, sync: true }))?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    for (from, start) in [(5, 0), (2, 2), (1, 1)] {
        let mut sender = TcpStream::connect(listener.local_addr()?)?;
        let (mut reader, _) = listener.accept()?;
        replay(&mut sender, &run, &mut attachment, from)?;
        drop(sender);
        let mut text = String::new();
        reader.read_to_string(&mut text)?;
        let messages: Vec<Value> = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(messages[0]["offset"], start);
        assert_eq!(messages[0]["length"], 6);
        let changes: Vec<_> = messages.iter().filter(|m| m.get("rows").is_some()).collect();
        assert_eq!(
            changes,
            vec![&json!({"offset":2,"rows":9,"columns":36}), &json!({"offset":2,"rows":12,"columns":56})]
        );
        assert_eq!(messages.last().unwrap(), &json!({"offset":2,"data":"Y2RlZg=="}));
        assert!(!text.contains("attachment"));
    }
    Ok(())
}
