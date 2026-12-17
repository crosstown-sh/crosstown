//! A decision grants one run on one target up to a specific cost.
//! A waiting owner holds neither queue.lock nor a target slot.
use super::{agent, directory, hex, key, latest, pin, read, verify};
use crate::{
    signals::Signals,
    state::{RunMeta, RunState, State, write_atomic},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub run: String,
    pub agent: Option<agent::Principal>,
    pub command_key: String,
    pub tree: Option<String>,
    pub target: String,
    // Bind a nonzero minimum even when two prices yield the same total.
    // Omit absent values to keep signatures on older quotes verifiable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_minutes: Option<u32>,
    pub maximum_units: f64,
    pub maximum_usd_micros: Option<u64>,
    pub over_budget: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<crate::state::budget::Limit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<crate::state::budget::Account>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    request: Request,
    allow: bool,
    signer: Option<String>,
    signature: String,
}

impl Answer {
    fn message(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "crosstown/approval/v1",
            &self.signer,
            self.allow,
            serde_json::to_value(&self.request)?,
        ))?)
    }
    fn check(&self, state: &State) -> Result<()> {
        let root = directory(state);
        if let Some(p) = pin(&root)? {
            let id = self.signer.as_deref().context("unsigned approval")?;
            ensure!(latest(&root, &p.admin)?.devices.iter().any(|d| d == id), "approver revoked");
            if let Some(principal) = &self.request.agent {
                ensure!(id == principal.issuer, "approval must come from the issuing device");
            }
            verify(id, &self.message()?, &self.signature)?;
        } else {
            ensure!(
                self.request.agent.is_none() && self.signer.is_none() && self.signature.is_empty(),
                "invalid local approval"
            );
        }
        Ok(())
    }
}

impl Request {
    fn summary(&self) -> String {
        let amount = self.maximum_usd_micros.map_or_else(
            || format!("up to {} units", self.maximum_units),
            |n| format!("up to {:.6} USD", n as f64 / 1e6),
        );
        let reason = if self.over_budget {
            self.limits
                .iter()
                .map(|l| {
                    format!(
                        "{} budget exceeded ({} {}, {:.6} USD left)",
                        l.scope,
                        l.name,
                        l.period.label(),
                        l.remaining_usd_micros as f64 / 1e6
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            "paid capacity".to_string()
        };
        let minimum = self.minimum_minutes.map(|n| format!(", minimum billing period {n}m")).unwrap_or_default();
        format!("{reason}, awaiting approval for {} ({amount}{minimum})", self.target)
    }

    fn answer(&self, state: &State) -> Result<Option<bool>> {
        let path = state.run_dir(&self.run).join("answer.json");
        if !path.try_exists()? {
            return Ok(None);
        }
        let answer: Answer = read(&path)?;
        if answer.request != *self {
            return Ok(None);
        }
        answer.check(state)?;
        Ok(Some(answer.allow))
    }

    pub fn approved(&self, state: &State) -> Result<bool> {
        Ok(self.answer(state)? == Some(true))
    }

    pub fn wait(
        &self,
        state: &State,
        meta: &RunMeta,
        sig: &Signals,
        mut proposal: serde_json::Value,
    ) -> Result<Option<bool>> {
        let dir = state.run_dir(&self.run);
        let summary = self.summary();
        proposal["approval"] = serde_json::to_value(self)?;
        proposal["approval_revision"] = revision(self)?.into();
        let mut save = |status: &str, message: &str| -> Result<()> {
            proposal["approval_state"] = status.into();
            proposal["summary"] = message.into();
            write_atomic(&dir.join("placement.json"), &serde_json::to_vec_pretty(&proposal)?)?;
            Ok(())
        };
        save("pending", &summary)?;
        write_atomic(&dir.join("approval.json"), &serde_json::to_vec(self)?)?;
        eprintln!("xt: {summary}. Use xt approve {}", self.run);
        loop {
            if sig.stop().is_some() {
                save("cancelled", "Cancelled while awaiting approval")?;
                return Ok(None);
            }
            agent::check_run(state, meta)?;
            if let Some(answer) = self.answer(state)? {
                if answer {
                    save("approved", "Approved, checking availability again")?;
                } else {
                    save("denied", "Spending request denied")?;
                }
                return Ok(Some(answer));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn pending(state: &State, meta: &RunMeta) -> Result<Request> {
    let path = state.run_dir(&meta.id).join("approval.json");
    let request: Request = read(&path).context("no approval requested for this run")?;
    ensure!(
        meta.state == RunState::Queued
            && state.owner_alive(&meta.id)
            && meta.id == request.run
            && request.account == meta.account
            && request.agent == meta.demand.principal
            && request.command_key == meta.demand.key,
        "request is no longer pending"
    );
    ensure!(request.answer(state)?.is_none(), "already answered");
    Ok(request)
}

fn revision(request: &Request) -> Result<String> {
    let bytes = serde_json::to_vec(request)?;
    Ok(hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref()))
}

pub fn review(state: &State, meta: &RunMeta) -> Option<serde_json::Value> {
    if meta.state != RunState::Queued {
        return None;
    }
    let request = pending(state, meta).ok()?;
    Some(serde_json::json!({"revision":revision(&request).ok()?,"request":request}))
}

pub fn decide(state: &State, run: &str, deny: bool) -> Result<i32> {
    let meta = state.find_run(run)?;
    let target = answer(state, &meta, deny, None)?;
    println!("{} run {} on {}", if deny { "denied" } else { "approved" }, meta.id, target);
    Ok(0)
}

/// From a browser require the complete ID and the exact request reviewed.
/// The quote may have changed between rendering and clicking the button.
pub fn decide_reviewed(state: &State, id: &str, deny: bool, expected: &str) -> Result<()> {
    let meta = state.read_meta(id)?;
    ensure!(meta.id == id, "incorrect run");
    answer(state, &meta, deny, Some(expected))?;
    Ok(())
}

fn answer(state: &State, meta: &RunMeta, deny: bool, expected: Option<&str>) -> Result<String> {
    ensure!(!agent::present(), "only a member may approve");
    let dir = state.run_dir(&meta.id);
    let path = dir.join("approval.json");
    let request = pending(state, meta)?;
    if let Some(expected) = expected {
        ensure!(revision(&request)? == expected, "approval request changed");
    }
    let root = directory(state);
    let mut answer = Answer { request, allow: !deny, signer: None, signature: String::new() };
    if let Some(p) = pin(&root)? {
        answer.signer = Some(p.device.clone());
        answer.signature = hex(key::load(&p.device)?.sign(&answer.message()?).as_ref());
    }
    answer.check(state)?;
    let _guard = state.lock(&format!("runs/{}/approval.lock", meta.id))?;
    ensure!(
        state.read_meta(&meta.id)? == *meta
            && state.owner_alive(&meta.id)
            && read::<Request>(&path)? == answer.request
            && answer.request.answer(state)?.is_none(),
        "approval request changed"
    );
    write_atomic(&dir.join("answer.json"), &serde_json::to_vec(&answer)?)?;
    Ok(answer.request.target)
}

#[test]
fn approval_binds_the_minimum_without_changing_legacy_signed_bytes() -> Result<()> {
    let old = r#"{"run":"id","agent":null,"command_key":"key","tree":null,"target":"runner","maximum_units":15.0,"maximum_usd_micros":7500000,"over_budget":false}"#;
    let mut quote: Request = serde_json::from_str(old)?;
    assert_eq!(serde_json::to_string(&quote)?, old);
    let initial = revision(&quote)?;
    quote.minimum_minutes = Some(10);
    assert_ne!(revision(&quote)?, initial);
    let reviewed = revision(&quote)?;
    quote.minimum_minutes = Some(12);
    assert_ne!(revision(&quote)?, reviewed);
    assert!(quote.summary().contains("minimum billing period 12m"));
    Ok(())
}
