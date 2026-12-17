//! Disposable local guests. Only the job protocol crosses the VM boundary.
//! No host directory, environment, QEMU monitor or network enters the guest.
mod engine;
mod guest;
mod lending;
#[cfg(test)]
mod tests;
mod wire;
pub mod worker;

use super::{Job, Outcome};
use crate::{
    admission::Resources,
    config::{Target, TreePolicy},
    connector::{Capabilities, Connector, Cx, Delivery, Local, Machine, MachineProvider, Profile},
    proc, results,
    state::{RunMeta, RunState, write_atomic},
};
use anyhow::{Context, Result, ensure};
pub use engine::Engine;
pub use guest::guest;
use std::time::Instant;

pub struct Vm;

pub(crate) fn resources(t: &Target) -> Option<Resources> {
    let image = t.vm.as_ref()?.image(t).ok()?;
    Some(Resources { cpu: image.cpus, mem: u64::from(image.memory_mib) << 20, disk: image.disk_bytes })
}

/// These are the only image fields exposed to the CLI and local workspace.
/// Paths and unrelated images in the provider catalogue stay private.
pub(crate) fn describe(t: &Target) -> Option<serde_json::Value> {
    let engine = t.vm.as_ref()?;
    let image = engine.image(t).ok()?;
    serde_json::to_value(worker::Offer::from_image(engine, image)).ok()
}

pub(crate) fn print_image(image: &serde_json::Value) {
    println!(
        "  offline VM ({})  {} vCPUs, {} MiB memory, {} bytes of disposable disk",
        image["engine"].as_str().unwrap_or_default(),
        image["cpus"],
        image["memory_mib"],
        image["disk_bytes"]
    );
    println!("  image {}", image["id"].as_str().unwrap_or_default());
}

fn engine(t: &Target) -> Result<&Engine> {
    t.vm.as_ref().context("vm requires [providers.NAME.vm]")
}

pub(crate) fn validate(t: &Target) -> Result<()> {
    engine(t)?.image(t)?;
    ensure!(
        t.os().as_deref() == Some("linux") && t.arch().as_deref() == Some("x64"),
        "qemu-kvm requires a Linux x64 guest"
    );
    ensure!(t.egress.as_ref().is_some_and(Vec::is_empty), "VM requires egress = []");
    ensure!(
        t.is_own() && t.budget.is_none() && t.included_minutes.is_none() && t.billing.is_none(),
        "VM requires a local owned engine"
    );
    ensure!(
        t.host.is_none()
            && t.work_dir.is_none()
            && t.ssh.is_none()
            && t.xtd_path.is_none()
            && t.cache.is_none()
            && t.cache_key_files.is_empty()
            && t.executor.is_none(),
        "VM jobs require a disposable local disk"
    );
    ensure!(
        t.artifact_store.is_none() && t.secrets.is_empty() && t.provider_secrets.is_none(),
        "offline VMs cannot receive secrets or an artifact store"
    );
    Ok(())
}

impl Connector for Vm {
    fn connection_scope(&self) -> &'static str {
        "VM host and image availability"
    }
    fn connection_help(&self) -> &'static str {
        "Check KVM access and the approved image on this host."
    }
    fn profile(&self) -> Profile {
        Profile { delivery: Delivery::Sandbox, trust: "own" }
    }
    fn capabilities(&self, t: &Target) -> Capabilities {
        let mut features = vec!["resources", "image", "live_log", "no_source", "egress_control", "offline"];
        if t.tree != Some(TreePolicy::Committed) {
            features.push("dirty_tree")
        }
        if t.browser {
            features.push("browser")
        }
        Capabilities { profile: self.profile(), runtime: "vm", features }
    }
    fn check(&self, cx: &Cx) -> Result<String> {
        let e = engine(cx.target)?;
        let image = e.image(cx.target)?;
        e.probe(image)?;
        image.copy_verified(None, None)?;
        Ok(format!("offline Linux x64 VM image verified, {} vCPUs, {} MiB", image.cpus, image.memory_mib))
    }
    fn probe_until(
        &self,
        cx: &Cx,
        _software: crate::software::Scan,
        deadline: Option<Instant>,
    ) -> Result<crate::capacity::Reading> {
        let e = engine(cx.target)?;
        e.probe(e.image(cx.target)?)?;
        let mut reading = Local.probe_until(cx, crate::software::Scan::Capacity, deadline)?;
        reading.image_cached = Some(true);
        Ok(reading)
    }
}
impl MachineProvider for Vm {
    fn acquire<'a>(&self, _: &Job<'a>) -> Result<Machine<'a>> {
        Ok(Machine::Vm)
    }
    fn reconcile(&self, cx: &Cx, m: &RunMeta, _: u32) -> Result<()> {
        ensure!(
            m.execution.as_ref() == Some(&crate::state::Execution::for_target(cx.target))
                && cx.state.owner_gone(&m.id)?,
            "VM owner or target changed"
        );
        // The VMM dies with the client thread, and its boot disk is anonymous.
        Ok(())
    }
    fn sweep(&self, cx: &Cx) -> Result<i32> {
        for m in cx.state.runs()? {
            if m.state == RunState::Running
                && m.target.as_deref() == Some(cx.name)
                && m.execution.as_ref() == Some(&crate::state::Execution::for_target(cx.target))
                && cx.state.owner_gone(&m.id)?
            {
                cx.state.transition(&mut m.clone(), RunState::Cancelled, |r| self.reconcile(cx, r, 0))?;
            }
        }
        Ok(0)
    }
}

pub(crate) fn run(job: &Job) -> Result<Outcome> {
    let e = engine(job.target)?;
    let image = e.image(job.target)?;
    e.probe(image)?;
    let (request, source) = wire::prepare(job)?;
    let mut disk = tempfile::tempfile_in(&job.state.root)?;
    image.copy_verified(Some(&mut disk), job.deadline)?;
    let cfg = crate::config::Config::load()?;
    let current = cfg.target(job.target_name)?;
    ensure!(engine(current)? == e && current.image == job.target.image, "VM policy changed before launch");
    proc::check(job.deadline)?;
    let dir = job.state.run_dir(job.id);
    let record = |started: bool, removed: bool, exit: Option<i32>| -> Result<()> {
        let receipt = serde_json::json!({"engine":e.engine,"image":image.id,"offline":true,"cpus":image.cpus,"memory_mib":image.memory_mib,"disk_bytes":image.disk_bytes,"ready":started,"removed":removed,"exit":exit});
        write_atomic(&dir.join("remote.json"), &serde_json::to_vec(&receipt)?)?;
        Ok(())
    };
    record(false, false, None)?;
    let mut vm = e.boot(image, disk, false)?;
    let mut ready = false;
    let response = wire::exchange(&mut vm, job, &request, source, || {
        ready = true;
        job.startup.ready();
        record(true, false, None)
    });
    vm.stop()?;
    record(ready, true, response.as_ref().ok().map(|r| r.code))?;
    let reply = response?;
    if let Some(file) = reply.results
        && let Err(err) = results::accept(job, reply.code, file)
    {
        eprintln!("xt: VM result collection failed: {err:#}");
    }
    if let Some(file) = reply.fetch
        && let Err(err) = super::container::worker::accept(file, &job.fetch_dir(), job.fetch)
    {
        eprintln!("xt: VM fetch failed: {err:#}");
    }
    Ok(Outcome::Exited(reply.code))
}
