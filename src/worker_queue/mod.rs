//! A queue shared by native workers using one private work directory.
//! The client owns its place through a live transport. A place is not a
//! licence to execute: the supervisor must also take the real slot lock.
mod client;
mod lending;
pub(crate) use lending::Lending;
pub(crate) const SERVICE_WORK: &str = "/var/lib/crosstown-worker/work";

pub const HEARTBEAT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
pub const STREAM_RESERVE: &str = "reserve-live";
pub use crate::connector::Runtime;
use crate::identity::worker;
pub use crate::identity::worker::Binding;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedTicket {
    request: Request,
    signer: String,
    signature: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Challenge {
    turn: String,
}

/// The signature covers the exact bytes passed to the supervisor, including
/// the checkout, environment, setup, lease ID, results and timeout.
pub struct Launch<'a> {
    pub workspace: &'a str,
    pub slot: u32,
    pub id: &'a str,
    pub signature: Option<&'a str>,
    pub operation: serde_json::Value,
    runtime: Runtime,
    vm: Option<crate::worker_vm::Offer>,
}

impl<'a> Launch<'a> {
    pub fn command(
        mode: &str,
        workspace: &'a str,
        slot: u32,
        id: &'a str,
        input: &'a [u8],
    ) -> anyhow::Result<(Self, &'a [u8])> {
        let (signature, body) = if let Some(bytes) = input.strip_prefix(b"signed-v1 ") {
            anyhow::ensure!(bytes.get(128) == Some(&b'\n'), "invalid worker signature header");
            (Some(std::str::from_utf8(&bytes[..128])?), &bytes[129..])
        } else {
            (None, input)
        };
        let runtime = match mode {
            "run-container" => Runtime::Container,
            "run-vm" => Runtime::Vm,
            _ => Runtime::Host,
        };
        #[derive(Deserialize)]
        struct VmRequest {
            vm: crate::worker_vm::Offer,
        }
        let vm = if runtime == Runtime::Vm { Some(serde_json::from_slice::<VmRequest>(body)?.vm) } else { None };
        Ok((
            Self {
                workspace,
                slot,
                id,
                signature,
                runtime,
                vm,
                operation: worker::command(mode, workspace, slot, id, body),
            },
            body,
        ))
    }

    pub fn reserve(
        workspace: &'a str,
        slot: u32,
        id: &'a str,
        (ttl, idle): (u64, u64),
        foreground: bool,
        turn: Option<&str>,
        signature: Option<&'a str>,
    ) -> Self {
        Self {
            workspace,
            slot,
            id,
            signature,
            runtime: Runtime::Host,
            vm: None,
            operation: serde_json::json!([
                if foreground { STREAM_RESERVE } else { "reserve" },
                workspace,
                slot,
                id,
                ttl,
                idle,
                turn
            ]),
        }
    }
}
mod host;
pub(crate) use client::{Connection, Line, status, turn};
pub use host::{Control, SessionAccess, claim, control, leased, roster, serve, ssh_enabled, summary, wake};
pub(crate) use host::{direct_policy, lending_policy, service_policy};

/// Probe-only exit status. Waiting for capacity cannot fix worker admission.
pub const POLICY_ERROR: i32 = 78;

#[derive(Debug)]
pub(crate) struct Refused(pub &'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

use crate::{admission::Resources, classify::Class};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobDemand {
    class: Class,
    needs: Resources,
    peak: Option<u64>,
}

impl JobDemand {
    pub(crate) fn from_meta(meta: &crate::state::RunMeta) -> Self {
        Self {
            class: meta.demand.class,
            needs: meta.demand.needs,
            peak: meta.claim.as_ref().and_then(|c| c.learned_peak),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    id: String,
    turn: String,
    workspace: String,
    cache_key: Option<String>,
    agent: bool,
    class: Class,
    needs: Resources,
    peak: Option<u64>,
    slots: u32,
    // Keep the exact signed encoding of existing host tickets.
    #[serde(default, skip_serializing_if = "Runtime::host", deserialize_with = "ticket_runtime")]
    runtime: Runtime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vm_image: Option<String>,
}

// Host tickets omit this field in the signed bytes. Accept only explicit guest runtimes.
fn ticket_runtime<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Runtime, D::Error> {
    match Runtime::deserialize(de)? {
        r @ (Runtime::Container | Runtime::Vm) => Ok(r),
        _ => Err(serde::de::Error::custom("invalid worker ticket runtime")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Status {
    Waiting { reason: String },
    Ready { slot: u32 },
    Refused { reason: String },
}

/// Aggregate queue state only. Never publish another caller's ticket.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Summary {
    #[serde(default, skip_serializing_if = "Runtime::host")]
    pub minimum_runtime: Runtime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yield_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_wait: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draining: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roster_revision: Option<String>,
    pub waiting: usize,
    pub offered: Vec<u32>,
}
