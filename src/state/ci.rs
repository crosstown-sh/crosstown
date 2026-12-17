//! A metered slot and its maximum charge are claimed together, before dispatch.
//! The command can finish without the provider telling us what it billed.
//! Keep that reservation until the evidence and ledger entry are both on disk.
use std::{fs, io, path::PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::{LedgerEntry, RunMeta, RunState, State, write_atomic};
use crate::{config::Target, time};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reservation {
    #[serde(default)]
    pub minimum_minutes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge: Option<super::budget::Charge>,
    pub provider: String,
    pub rate: f64,
    pub(crate) destination: String,
}

pub(crate) fn billable_units(seconds: u64, minimum_minutes: u32, rate: f64) -> f64 {
    if seconds == 0 {
        return 0.0;
    }
    seconds.div_ceil(60).max(minimum_minutes.into()) as f64 * rate
}

impl Reservation {
    pub fn units(&self, seconds: u64) -> f64 {
        billable_units(seconds, self.minimum_minutes, self.rate)
    }
    pub fn new(name: &str, t: &Target) -> Self {
        // A renamed/reconfigured target must never direct a recovery request
        // to a different account. Keep URLs (which may contain secrets) out of state.
        let identity = (&t.kind.name(), &t.api_url, &t.repo, &t.workflow, &t.project, &t.definition_id, &t.push_url);
        let bytes = if let Some(app) = &t.github_app {
            serde_json::to_vec(&(identity, &app.client_id, app.installation_id, &t.branch)).unwrap()
        } else if let Some(spec) = &t.job_provider {
            serde_json::to_vec(&(identity, spec, &t.provider, &t.offer, &t.fallback_offers)).unwrap()
        } else if let Some(spec) = &t.machine {
            let single = (identity, spec, &t.provider, &t.offer, &t.user, &t.work_dir, t.port);
            if t.fallback_offers.is_empty() {
                serde_json::to_vec(&single).unwrap()
            } else {
                serde_json::to_vec(&(single, &t.fallback_offers)).unwrap()
            }
        } else {
            serde_json::to_vec(&identity).unwrap()
        };
        let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
        Self {
            minimum_minutes: t.minimum_minutes,
            charge: None,
            provider: t.provider_name(name),
            rate: if t.is_own() { 0.0 } else { t.rate() },
            destination: digest.as_ref().iter().map(|b| format!("{b:02x}")).collect(),
        }
    }

    pub fn verify(&self, name: &str, t: &Target) -> Result<()> {
        ensure!(
            self.destination == Self::new(name, t).destination,
            "{name}: provider destination changed since dispatch"
        );
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Prepared,
    Intended,
    Active,
    #[default] // old remote.json records have identifiers but no confirmation
    Unresolved,
    Confirmed(u64),
}

/// A scratch ref is a separate obligation from the job and its charge.
/// Its name is derived from the run id and its expected tip is RunMeta.tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BranchPhase {
    Intended,
    Active,
    Unresolved,
    Discharged,
}

#[derive(Serialize, Deserialize)]
pub struct Branch {
    pub root: PathBuf,
    pub phase: BranchPhase,
}

/// A successful platform probe and second provider inspection. These are
/// the keys the client allowed, not a claim about which one SSH negotiated.
#[derive(Serialize, Deserialize)]
pub struct SshPins {
    pub port: u16,
    pub allowed_fingerprints: Vec<String>,
}

/// Preserve the keys older xt readers use, including --input.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Dispatch {
    phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<crate::external::Claim>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshPins>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executor: Option<crate::external::Claim>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub egress: Option<Vec<String>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub egress_confirmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_secrets: Option<Vec<String>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub provider_secrets_confirmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<crate::external::executor::Receipt>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unavailable_offers: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<Branch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<(RunState, Option<i32>)>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub github_dispatched: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub github_run: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circleci_pipeline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circleci_workflow: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kept: Option<String>,
}

pub enum Event<'a> {
    Prepare,
    IntendBranch(&'a std::path::Path),
    Branch(BranchPhase),
    Finished(RunState, Option<i32>),
    OfferUnavailable(usize),
    IntendMachine(crate::external::Claim),
    /// The provider answered a create for this offer by saying it was full.
    /// That answer is evidence nothing was made, so the next offer may go.
    MachineRefused(usize),
    MachineIdentified(&'a str),
    /// A deletion the provider is carrying out, tracked until it completes.
    MachineDeleting(&'a str),
    VerifiedSsh(SshPins),
    IntendJob {
        claim: crate::external::Claim,
        egress: Option<&'a [String]>,
        secrets: Option<&'a [String]>,
    },
    JobIdentified {
        id: &'a str,
        submission_confirmed: bool,
    },
    JobCompleted(crate::external::executor::Receipt),
    IntendGithub,
    IntendCircle,
    GithubRun(u64),
    Pipeline(&'a str),
    Workflow(&'a str),
    Confirm(u64),
    Kept(&'a str),
}

impl Dispatch {
    pub fn seconds(&self) -> Option<u64> {
        match self.phase {
            Phase::Prepared => Some(0), // submission never began
            Phase::Confirmed(secs) => Some(secs),
            _ => None,
        }
    }

    pub fn open_branch(&self) -> Option<&Branch> {
        self.branch.as_ref().filter(|b| b.phase != BranchPhase::Discharged)
    }

    fn apply(&mut self, event: Event<'_>) -> Result<()> {
        use Event::*;
        match event {
            IntendBranch(root) if self.phase == Phase::Prepared && self.branch.is_none() => {
                self.branch = Some(self::Branch { root: root.to_path_buf(), phase: BranchPhase::Intended });
            }
            Branch(next) => {
                use BranchPhase::*;
                let b = self.branch.as_mut().context("missing scratch branch intent")?;
                ensure!(
                    matches!(
                        (b.phase, next),
                        (Intended, Active | Unresolved | Discharged)
                            | (Active, Unresolved | Discharged)
                            | (Unresolved, Discharged)
                    ),
                    "invalid branch transition {:?} -> {next:?}",
                    b.phase
                );
                ensure!(
                    next != Discharged || matches!(self.phase, Phase::Prepared | Phase::Confirmed(_)),
                    "CI job is not yet confirmed finished"
                );
                b.phase = next;
            }
            OfferUnavailable(index)
                if self.phase == Phase::Prepared && self.branch.is_none() && index == self.unavailable_offers.len() =>
            {
                self.unavailable_offers.push(index);
            }
            IntendJob { claim, egress, secrets }
                if self.phase == Phase::Prepared
                    && self.branch.is_none()
                    && claim.offer_index == self.unavailable_offers.len() =>
            {
                self.egress = egress.map(<[String]>::to_vec);
                self.provider_secrets = secrets.map(<[String]>::to_vec);
                self.executor = Some(claim);
                self.phase = Phase::Intended;
            }
            JobIdentified { id, submission_confirmed }
                if matches!(self.phase, Phase::Intended | Phase::Unresolved)
                    && self.executor.as_ref().is_some_and(|c| c.id.is_none()) =>
            {
                // Learning a job ID during recovery cannot attest to run policy.
                self.egress_confirmed = submission_confirmed && self.egress.is_some();
                self.provider_secrets_confirmed = submission_confirmed && self.provider_secrets.is_some();
                self.executor.as_mut().unwrap().id = Some(id.to_owned());
                if self.phase == Phase::Intended {
                    self.phase = Phase::Active;
                }
            }
            JobCompleted(output)
                if self.phase == Phase::Active
                    && self.output.is_none()
                    && self.executor.as_ref().is_some_and(|c| c.id.is_some()) =>
            {
                self.output = Some(output);
            }
            IntendMachine(claim)
                if self.phase == Phase::Prepared
                    && self.branch.is_none()
                    && claim.offer_index == self.unavailable_offers.len() =>
            {
                self.machine = Some(claim);
                self.phase = Phase::Intended;
            }
            MachineRefused(index)
                if self.phase == Phase::Intended
                    && self.branch.is_none()
                    && index == self.unavailable_offers.len()
                    && self.machine.as_ref().is_some_and(|c| c.id.is_none() && c.offer_index == index) =>
            {
                self.machine = None;
                self.unavailable_offers.push(index);
                self.phase = Phase::Prepared;
            }
            MachineIdentified(id)
                if matches!(self.phase, Phase::Intended | Phase::Unresolved)
                    && self.machine.as_ref().is_some_and(|c| c.id.is_none()) =>
            {
                self.machine.as_mut().unwrap().id = Some(id.to_owned());
                if self.phase == Phase::Intended {
                    self.phase = Phase::Active;
                }
            }
            MachineDeleting(op)
                if matches!(self.phase, Phase::Active | Phase::Unresolved)
                    && self.machine.as_ref().is_some_and(|c| c.id.is_some()) =>
            {
                self.machine.as_mut().unwrap().deletion = Some(op.to_owned());
            }
            VerifiedSsh(pins)
                if self.phase == Phase::Active
                    && self.ssh.is_none()
                    && self.machine.as_ref().is_some_and(|c| c.id.is_some()) =>
            {
                self.ssh = Some(pins);
            }
            IntendGithub | IntendCircle
                if self.phase == Phase::Prepared
                    && self.open_branch().is_some_and(|b| b.phase == BranchPhase::Active) =>
            {
                self.github_dispatched = matches!(event, IntendGithub);
                self.phase = Phase::Intended;
            }
            Finished(state, exit) if self.outcome.is_none() => {
                self.outcome = Some((state, exit));
                if self.seconds().is_none() {
                    self.phase = Phase::Unresolved;
                }
            }
            Kept(name) if self.github_run.is_some() && self.kept.is_none() => self.kept = Some(name.into()),
            _ if self.seconds().is_some() => bail!("provider charge is already confirmed"),
            GithubRun(id) if self.github_dispatched && self.github_run.is_none() => {
                self.github_run = Some(id);
                self.phase = Phase::Active;
            }
            Pipeline(id)
                if self.executor.is_none()
                    && self.machine.is_none()
                    && !self.github_dispatched
                    && self.circleci_pipeline.is_none() =>
            {
                self.circleci_pipeline = Some(id.into());
                self.phase = Phase::Active;
            }
            Workflow(id) if self.circleci_pipeline.is_some() && self.circleci_workflow.is_none() => {
                self.circleci_workflow = Some(id.into());
            }
            Confirm(secs) => self.phase = Phase::Confirmed(secs),
            _ => bail!("invalid provider transition from {:?}", self.phase),
        }
        Ok(())
    }
}

impl State {
    pub fn dispatch(&self, id: &str) -> Result<Option<Dispatch>> {
        match fs::read(self.run_dir(id).join("remote.json")) {
            Ok(data) => Ok(Some(serde_json::from_slice(&data).context("invalid provider dispatch record")?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn record_ci(&self, id: &str, event: Event<'_>) -> Result<()> {
        let _lock = self.lock(&format!("runs/{id}/ci.lock"))?;
        let record = match (self.dispatch(id)?, event) {
            (None, Event::Prepare) => Dispatch { phase: Phase::Prepared, ..Default::default() },
            (None, _) => bail!("run {id}: missing provider intent"),
            (Some(mut record), e) => {
                record.apply(e)?;
                record
            }
        };
        write_atomic(&self.run_dir(id).join("remote.json"), &serde_json::to_vec(&record)?)
            .with_context(|| format!("run {id}: can't record provider dispatch"))
    }

    /// A retry after a crash between the ledger append and final meta write
    /// must find the same entry, even if the month has changed.
    pub fn settle_ci(&self, m: &RunMeta, reservation: &Reservation, seconds: u64) -> Result<()> {
        let started = m.started.context("provider job has no start time")?;
        let month = time::month(started);
        let _lock = self.lock("ledger.lock")?;
        if self.read_ledger(&month)?.iter().any(|e| e.run == m.id && e.core_seconds.is_none()) {
            return Ok(());
        }
        self.append_ledger(
            &month,
            &LedgerEntry {
                warm_pool: m.warm_pool,
                warm_parent: None,
                unpriced: reservation.charge.is_none() && reservation.units(seconds) > 0.0,
                account: m.account.clone(),
                principal: m.demand.principal.clone(),
                usd_micros: reservation.charge.as_ref().map_or(0, |c| c.actual(reservation.units(seconds))),
                run: m.id.clone(),
                target: m.target.clone().context("provider job has no target")?,
                provider: reservation.provider.clone(),
                seconds,
                billed_minutes: reservation.units(seconds),
                core_seconds: None,
                session_started: None,
                gb_seconds: None,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::RunState;
    use super::*;

    #[test]
    fn a_failed_intent_write_and_a_lost_answer_have_different_charges() {
        let dir = tempfile::tempdir().unwrap();
        let s = State::at(dir.path().into()).unwrap();
        let (id, _owner) = s.reserve_run().unwrap();
        let seconds = || s.dispatch(&id).unwrap().unwrap().seconds();
        s.record_ci(&id, Event::Prepare).unwrap();
        assert!(s.record_ci(&id, Event::GithubRun(9)).is_err());
        assert!(s.record_ci(&id, Event::IntendGithub).is_err());
        s.record_ci(&id, Event::IntendBranch(dir.path())).unwrap();
        s.record_ci(&id, Event::Branch(BranchPhase::Active)).unwrap();
        let tmp = s.run_dir(&id).join(format!("remote.tmp{}", std::process::id()));
        fs::create_dir(&tmp).unwrap();
        assert!(s.record_ci(&id, Event::IntendGithub).is_err());
        assert_eq!(seconds(), Some(0));
        fs::remove_dir(tmp).unwrap();
        s.record_ci(&id, Event::IntendGithub).unwrap();
        assert_eq!(seconds(), None);
        assert!(s.record_ci(&id, Event::IntendGithub).is_err());
        assert!(s.record_ci(&id, Event::Pipeline("wrong")).is_err());
        assert!(s.record_ci(&id, Event::Branch(BranchPhase::Discharged)).is_err());
        s.record_ci(&id, Event::Finished(RunState::Failed, None)).unwrap();
        assert_eq!(seconds(), None);
        s.record_ci(&id, Event::Confirm(90)).unwrap();
        assert!(s.record_ci(&id, Event::Confirm(0)).is_err());
        assert_eq!(seconds(), Some(90));
        s.record_ci(&id, Event::Branch(BranchPhase::Discharged)).unwrap();
        assert!(s.record_ci(&id, Event::Branch(BranchPhase::Active)).is_err());
    }

    #[test]
    fn a_refused_create_frees_the_next_offer_but_never_after_an_id() {
        let dir = tempfile::tempdir().unwrap();
        let s = State::at(dir.path().into()).unwrap();
        let (id, _owner) = s.reserve_run().unwrap();
        let claim = |index: usize| -> crate::external::Claim {
            serde_json::from_value(serde_json::json!({"name":"xt-0123456789abcdef0123456789abcdef","lease":id,
                "offer_index":index,"started":1,"expires_at":100,"id":null}))
            .unwrap()
        };
        let record = || s.dispatch(&id).unwrap().unwrap();
        s.record_ci(&id, Event::Prepare).unwrap();
        assert!(s.record_ci(&id, Event::MachineRefused(0)).is_err());
        s.record_ci(&id, Event::IntendMachine(claim(0))).unwrap();
        assert!(s.record_ci(&id, Event::MachineRefused(1)).is_err());
        s.record_ci(&id, Event::MachineRefused(0)).unwrap();
        assert_eq!(record().seconds(), Some(0));
        assert!(record().machine.is_none());
        assert_eq!(record().unavailable_offers, [0]);
        assert!(s.record_ci(&id, Event::IntendMachine(claim(0))).is_err());
        s.record_ci(&id, Event::IntendMachine(claim(1))).unwrap();
        assert!(s.record_ci(&id, Event::MachineDeleting("bdop_early")).is_err());
        s.record_ci(&id, Event::MachineIdentified("bx_23456789")).unwrap();
        assert!(s.record_ci(&id, Event::MachineRefused(1)).is_err());
        s.record_ci(&id, Event::MachineDeleting("bdop_first")).unwrap();
        s.record_ci(&id, Event::Finished(RunState::Done, Some(0))).unwrap();
        s.record_ci(&id, Event::MachineDeleting("bdop_again")).unwrap();
        assert_eq!(record().machine.unwrap().deletion.as_deref(), Some("bdop_again"));
        assert_eq!(record().seconds(), None);
        s.record_ci(&id, Event::Confirm(5)).unwrap();
        assert!(s.record_ci(&id, Event::MachineDeleting("bdop_late")).is_err());
    }

    #[test]
    fn retrying_a_failed_ledger_write_books_once_in_the_original_month() {
        let dir = tempfile::tempdir().unwrap();
        let s = State::at(dir.path().into()).unwrap();
        let run = RunMeta { id: "old".into(), target: Some("gh".into()), started: Some(1), ..Default::default() };
        let ci = Reservation {
            minimum_minutes: 0,
            charge: None,
            provider: "pool".into(),
            rate: 2.0,
            destination: "test".into(),
        };
        let path = dir.path().join("ledger/1970-01.jsonl");
        fs::create_dir(&path).unwrap();
        assert!(s.settle_ci(&run, &ci, 61).is_err());
        fs::remove_dir(path).unwrap();
        for _ in 0..2 {
            s.settle_ci(&run, &ci, 61).unwrap();
        }
        let charges = s.ledger("1970-01").unwrap();
        assert_eq!(charges.len(), 1);
        assert_eq!(charges[0].billed_minutes, 4.0);
    }
}
