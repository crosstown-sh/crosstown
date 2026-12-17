//! Newline-delimited MCP over stdio. Only the dispatcher writes stdout.
//! A queued tool must leave the connection free for inspection or cancellation.
pub(crate) mod tools;
mod worker;
use crate::{identity::agent, signals::Signals, state::State};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const VERSION: &str = "2025-11-25";
const MAX_FRAME: u64 = 1 << 20;
const ACTIVE: usize = 8;

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
fn reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn send(response: Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &response)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

struct Job {
    id: Value,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<Result<Value>>,
}

#[derive(Default)]
struct Server {
    negotiated: bool,
    ready: bool,
    jobs: Vec<Job>,
}

impl Server {
    fn handle(&mut self, request: Value) -> Option<Value> {
        let id = &request["id"];
        let params = &request["params"];
        let Some(method) = request["method"].as_str().filter(|_| request["jsonrpc"] == "2.0") else {
            return Some(error(&Value::Null, -32600, "Invalid request"));
        };
        if request.get("id").is_none() {
            match method {
                "notifications/initialized" if self.negotiated => self.ready = true,
                "notifications/cancelled" => {
                    if let Some(job) = self.jobs.iter().find(|j| j.id == params["requestId"]) {
                        job.cancel.store(true, Ordering::Release);
                    }
                }
                _ => (),
            }
            return None;
        }
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            return Some(error(&Value::Null, -32600, "Invalid request ID"));
        }
        if self.jobs.iter().any(|j| j.id == *id) {
            return Some(error(id, -32600, "Request already active"));
        }
        let value = match method {
            "initialize" if !self.negotiated => {
                let Some(version) = params["protocolVersion"].as_str() else {
                    return Some(error(id, -32602, "Missing protocolVersion"));
                };
                let version = match version {
                    "2025-03-26" | "2025-06-18" => version,
                    _ => VERSION,
                };
                self.negotiated = true;
                json!({"protocolVersion":version,"capabilities":{"tools":{}},
                    "serverInfo":{"name":"crosstown","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            _ if !self.ready => return Some(error(id, -32002, "Initialize the connection first")),
            "tools/list" => tools::list(),
            "tools/call" => {
                let args = match tools::arguments(params) {
                    Ok(args) => args,
                    Err(e) => return Some(error(id, -32602, &e.to_string())),
                };
                if self.jobs.len() >= ACTIVE {
                    return Some(error(id, -32000, "Too many active calls"));
                }
                let cancel = Arc::new(AtomicBool::new(false));
                let token = cancel.clone();
                let Ok(handle) = thread::Builder::new().spawn(move || worker::call(&args, &token)) else {
                    return Some(error(id, -32603, "Cannot start tool worker"));
                };
                self.jobs.push(Job { id: id.clone(), cancel, handle });
                return None;
            }
            _ => return Some(error(id, -32601, "Method not found")),
        };
        Some(reply(id, value))
    }

    fn collect(&mut self) -> Result<()> {
        while let Some(pos) = self.jobs.iter().position(|j| j.handle.is_finished()) {
            let job = self.jobs.swap_remove(pos);
            let result = match job.handle.join() {
                Ok(Ok(result)) => result,
                Ok(Err(e)) => worker::failure(&format!("{e:#}")),
                Err(_) => worker::failure("Tool worker interrupted"),
            };
            if !job.cancel.load(Ordering::Acquire) {
                send(reply(&job.id, result))?;
            }
        }
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for job in &self.jobs {
            job.cancel.store(true, Ordering::Release);
        }
        for job in self.jobs.drain(..) {
            let _ = job.handle.join();
        }
    }
}

fn read_frames(tx: mpsc::SyncSender<Option<Value>>) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        if input.by_ref().take(MAX_FRAME + 1).read_until(b'\n', &mut bytes)? == 0 {
            break;
        }
        let request = if bytes.len() as u64 > MAX_FRAME {
            if !bytes.ends_with(b"\n") {
                input.skip_until(b'\n')?;
            }
            None
        } else {
            serde_json::from_slice(&bytes).ok()
        };
        if tx.send(request).is_err() {
            break;
        }
    }
    Ok(())
}

pub fn serve(sig: &Signals, require_agent: bool) -> Result<i32> {
    let grant = agent::current(&State::open()?)?;
    anyhow::ensure!(!require_agent || grant.is_some(), "--require-agent needs a valid XT_KEY");
    let (tx, rx) = mpsc::sync_channel(4);
    thread::spawn(move || read_frames(tx));
    let mut server = Server::default();
    while sig.stop().is_none() {
        server.collect()?;
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(Some(request)) => {
                if let Some(response) = server.handle(request) {
                    send(response)?;
                }
            }
            Ok(None) => send(error(&Value::Null, -32700, "Invalid or oversized JSON frame"))?,
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(0)
}
