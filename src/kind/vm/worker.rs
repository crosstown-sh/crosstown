//! The owner chooses the VM engine, disk and shape. A caller can select
//! only an approved digest. Bind the same shape to admission and execution.
use super::{Engine, engine::Image, wire};
use crate::{admission::Resources, config::Target, proc, results, signals, worker_container};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    process::Command,
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    vm: Engine,
}

pub(crate) fn service_engine(data: &str) -> Result<Engine> {
    let p: Policy = toml::from_str(data).map_err(|_| anyhow::anyhow!("invalid worker vm.toml"))?;
    p.vm.validate()?;
    Ok(p.vm)
}

fn policy(work: &Path) -> Result<Engine> {
    let data = worker_container::read_policy(work, "vm.toml")?;
    service_engine(&data)
}

pub(crate) fn validate(t: &Target) -> Result<()> {
    ensure!(
        t.image.as_deref().is_some_and(worker_container::valid_image),
        "worker VM needs a complete sha256: image ID"
    );
    ensure!(t.worker_queue, "worker VM requires worker_queue = true");
    ensure!(t.os().as_deref() == Some("linux") && t.arch().as_deref() == Some("x64"), "worker VM requires Linux x64");
    ensure!(t.egress.as_ref().is_some_and(Vec::is_empty), "worker VM requires egress = []");
    ensure!(
        t.is_own() && t.budget.is_none() && t.included_minutes.is_none() && t.billing.is_none(),
        "worker VM requires an owned worker"
    );
    ensure!(
        t.vm.is_none() && t.container.is_none() && t.cache.is_none() && t.cache_key_files.is_empty(),
        "worker VM requires a disposable disk selected by the worker"
    );
    ensure!(
        t.secrets.is_empty() && t.provider_secrets.is_none() && t.artifact_store.is_none(),
        "offline VMs cannot receive secrets or an artifact store"
    );
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub engine: String,
    pub id: String,
    pub cpus: u32,
    pub memory_mib: u32,
    pub disk_bytes: u64,
}
impl Offer {
    pub(super) fn from_image(e: &Engine, i: &Image) -> Self {
        Self {
            engine: e.engine.clone(),
            id: i.id.clone(),
            cpus: i.cpus,
            memory_mib: i.memory_mib,
            disk_bytes: i.disk_bytes,
        }
    }
    pub(crate) fn resources(&self) -> Resources {
        Resources { cpu: self.cpus, mem: u64::from(self.memory_mib) << 20, disk: self.disk_bytes }
    }
    pub(crate) fn verify(&self, t: &Target) -> Result<()> {
        ensure!(
            t.worker_vm() && t.image.as_ref() == Some(&self.id) && self.engine == "qemu-kvm",
            "wrong worker VM image"
        );
        super::engine::validate_shape(self.cpus, self.memory_mib, self.disk_bytes)
    }
    fn approved<'a>(&self, e: &'a Engine) -> Result<&'a Image> {
        let image = e.lookup(&self.id)?;
        ensure!(Self::from_image(e, image) == *self, "worker VM offer changed");
        Ok(image)
    }
}
pub fn probe(work: &Path, id: &str) -> Result<Offer> {
    ensure!(work.join("queue.toml").is_file(), "worker VM requires queue.toml");
    let e = policy(work)?;
    let i = e.lookup(id)?;
    e.probe(i)?;
    Ok(Offer::from_image(&e, i))
}

pub struct Task<'a> {
    pub work: &'a Path,
    pub offer: &'a Offer,
    pub run: &'a str,
    pub workspace: &'a str,
    pub source: Option<(&'a Path, &'a str)>,
    pub rel: &'a str,
    pub env: &'a str,
    pub setup: &'a str,
    pub line: &'a str,
    pub deadline: Option<Instant>,
    pub results: &'a results::Spec,
    pub fetch: &'a [String],
}

impl Task<'_> {
    pub(super) fn prepare(&self) -> Result<(Vec<u8>, Option<std::fs::File>)> {
        self.results.offline()?;
        if let Some((root, commit)) = self.source {
            // Do not follow a branch's history or send a different run's snapshot.
            let mut git = Command::new("git");
            git.current_dir(root)
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args([
                    "--no-replace-objects",
                    "rev-list",
                    "--parents",
                    "-n",
                    "1",
                    &format!("refs/heads/xt/{}", self.run),
                    "--",
                ]);
            let out = proc::output_limited(&mut git, None, self.deadline, true, 4096)?;
            ensure!(
                out.status.success() && out.stdout == format!("{commit}\n").as_bytes(),
                "worker VM needs a pinned parentless snapshot"
            );
        }
        let request = wire::Request {
            run: self.run.into(),
            commit: None,
            bytes: 0,
            rel: self.rel.into(),
            script: self.env.into(),
            setup: (!self.setup.is_empty()).then(|| self.setup.into()),
            line: self.line.into(),
            fetch: self.fetch.to_vec(),
            results: self.results.clone(),
        };
        wire::prepare_payload(request, self.source, self.work, self.deadline)
    }

    pub fn execute(
        &self,
        stop: Arc<AtomicBool>,
        cancel: &Path,
        confirm: impl Fn() -> Result<()>,
    ) -> Result<(i32, serde_json::Value)> {
        signals::watch_worker(stop, cancel.to_path_buf());
        proc::check(self.deadline)?;
        let e = policy(self.work)?;
        let image = self.offer.approved(&e)?;
        e.probe(image)?;
        let (request, source) = self.prepare()?;
        let mut disk = tempfile::tempfile_in(self.work)?;
        image.copy_verified(Some(&mut disk), self.deadline)?;
        let authorize = || {
            proc::check(self.deadline)?;
            ensure!(policy(self.work)? == e, "worker VM policy changed");
            confirm()
        };
        authorize()?;
        let lending = crate::worker_queue::lending_policy(self.work)?;
        let mut vm = e.boot(image, disk, lending.is_some())?;
        let channel = wire::Channel {
            id: self.run,
            deadline: self.deadline,
            results: self.results.enabled(),
            fetch: !self.fetch.is_empty(),
            log: None,
        };
        use super::lending::{self, Completion};
        let reply = if let Some(policy) = lending {
            lending::exchange(&mut vm, &channel, &request, source, authorize, policy.grace(), move || {
                policy.owner_needs_machine(self.work)
            })
        } else {
            wire::exchange_to(&mut vm, &channel, &request, source, authorize).map(Completion::Finished)
        };
        vm.stop()?;
        match reply? {
            Completion::Finished(reply) => self.stage(reply),
            Completion::Preempted => {
                eprintln!("xtd: owner reclaimed the VM. This attempt has ended.");
                Ok((125, self.usage(125, true)))
            }
        }
    }

    pub(super) fn usage(&self, code: i32, preempted: bool) -> serde_json::Value {
        let mut usage = serde_json::json!({"run":self.run,"workspace":self.workspace,"exit":code,
            "containment":"vm","removed":true,"offline":true,"image":self.offer.id,"arch":"x64",
            "vm_image":self.offer,"no_source":self.source.is_none()});
        if preempted {
            usage["preempted"] = true.into();
        }
        usage
    }

    pub(super) fn stage(&self, reply: wire::Reply) -> Result<(i32, serde_json::Value)> {
        let mut usage = self.usage(reply.code, false);
        let dir = self.work.join("run");
        for (name, file) in [("results", reply.results), ("guest-files", reply.fetch)] {
            if let Some(mut f) = file {
                let mut save = || -> Result<()> {
                    let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
                    std::io::copy(&mut f, &mut temp)?;
                    temp.persist_noclobber(dir.join(format!("{name}-{}.zip", self.run))).context("stage VM output")?;
                    Ok(())
                };
                match save() {
                    Ok(()) => usage[name] = true.into(),
                    Err(e) => eprintln!("xt: could not stage VM {name}: {e:#}"),
                }
            }
        }
        Ok((reply.code, usage))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    #[test]
    fn policy_belongs_to_the_owner_and_the_offer_contains_no_paths() -> Result<()> {
        let work = tempfile::tempdir()?;
        let p = work.path().join("vm.toml");
        fs::write(&p, include_str!("../../../examples/vm/provider.toml"))?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
        // SAFETY: geteuid takes no arguments.
        if unsafe { libc::geteuid() } == 0 {
            assert!(policy(work.path()).is_err());
            return Ok(());
        }
        let e = policy(work.path())?;
        let image = e.lookup(&format!("sha256:{}", "0".repeat(64)))?;
        let mut offer = Offer::from_image(&e, image);
        assert_eq!(offer.approved(&e)?, image);
        let data = serde_json::to_string(&offer)?;
        assert!(!data.contains('/'));
        offer.cpus += 1;
        assert!(offer.approved(&e).is_err());
        offer.id = format!("sha256:{}", "1".repeat(64));
        assert!(offer.approved(&e).is_err());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o666))?;
        assert!(policy(work.path()).is_err());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
        fs::rename(&p, work.path().join("other"))?;
        symlink("other", p)?;
        assert!(policy(work.path()).is_err());
        Ok(())
    }
}
