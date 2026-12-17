//! The HTTP and MCP transports use the same typed argument allowlist.
//! Only a separately enabled local member session can submit a command.
use super::{Server, error, response};
use crate::{cli, mcp::tools, state::request};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::TcpStream,
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

pub const MAX_BODY: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    operation: String,
    arguments: Value,
}

fn arguments(body: &[u8]) -> Result<Vec<String>> {
    let Submission { operation, mut arguments } = serde_json::from_slice(body)?;
    ensure!(matches!(operation.as_str(), "run" | "lease" | "exec" | "release" | "session"), "unsupported operation");
    ensure!(arguments.is_object(), "arguments must be an object");
    if operation == "run" {
        // Naming a target on the CLI can normally imply paid access.
        // The HTTP client must explicitly request a spending review.
        if arguments.get("paid").is_none() {
            arguments["paid"] = json!("never");
        }
        ensure!(matches!(arguments["paid"].as_str(), Some("never" | "ask")), "invalid HTTP spending policy");
    }
    let args = tools::arguments(&json!({"name":format!("xt_{operation}"),"arguments":arguments}))?;
    cli::submitted(&args)?;
    Ok(args)
}

#[derive(Default)]
pub(super) struct Workers(Mutex<Vec<Child>>);

impl Workers {
    pub fn reap(&self) {
        if let Ok(mut children) = self.0.lock() {
            children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        }
    }

    fn start(&self, id: &str, args: &[String]) -> Result<bool> {
        let mut children = self.0.lock().ok().context("worker registry unavailable")?;
        if children.len() >= 64 {
            return Ok(false);
        }
        let child = Command::new(std::env::current_exe()?)
            .args(["__request", id, "--"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        children.push(child);
        Ok(true)
    }
}

impl Server {
    pub(super) fn operation(&self, socket: &mut TcpStream, path: &str, body: Option<&[u8]>) -> Result<()> {
        let Some(state) = self.state.as_ref().filter(|_| self.submit) else { return error(socket, "403 Forbidden") };
        let (id, cancel) = match path.strip_suffix("/cancel") {
            Some(id) if body == Some(&[][..]) => (id, true),
            _ => (path, false),
        };
        if !request::valid(id) {
            return error(socket, "404 Not Found");
        }
        let mut receipt = match request::lookup(state, id) {
            Ok(r) => r,
            Err(_) => return error(socket, "503 Service Unavailable"),
        };
        if cancel {
            let Some(current) = &receipt else { return error(socket, "404 Not Found") };
            if current.body["state"] != "running" || current.body["operation"] == "release" {
                return error(socket, "409 Conflict");
            }
            if request::cancel(state, id).is_err() {
                return error(socket, "503 Service Unavailable");
            }
            return response(
                socket,
                "202 Accepted",
                "application/json",
                Some(&json!({"version":1,"id":id,"cancellation_requested":true}).to_string()),
            );
        }
        if let Some(data) = body {
            let Ok(args) = arguments(data) else { return error(socket, "400 Bad Request") };
            let fingerprint = request::fingerprint(&args)?;
            if receipt.is_none() {
                match self.workers.start(id, &args) {
                    Ok(true) => (),
                    Ok(false) => return error(socket, "429 Too Many Requests"),
                    Err(_) => return error(socket, "503 Service Unavailable"),
                }
                // Only wait for the durable claim. Slot waits, approval and
                // execution must never occupy an HTTP connection.
                let until = Instant::now() + Duration::from_secs(2);
                loop {
                    match request::lookup(state, id) {
                        Ok(Some(found)) => {
                            receipt = Some(found);
                            break;
                        }
                        Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(10)),
                        _ => return error(socket, "503 Service Unavailable"),
                    }
                }
            }
            if receipt.as_ref().is_some_and(|r| r.fingerprint != fingerprint) {
                return error(socket, "409 Conflict");
            }
            if let Ok(mut cache) = self.cached.lock() {
                *cache = None;
            }
        }
        let Some(current) = receipt else { return error(socket, "404 Not Found") };
        let status = if body.is_some() && current.body["state"] == "running" { "202 Accepted" } else { "200 OK" };
        response(socket, status, "application/json", Some(&current.body.to_string()))
    }
}
