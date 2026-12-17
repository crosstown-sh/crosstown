//! Foreground maintenance only. Entering the queue or opening a dashboard
//! is never authority to start a machine in anticipation of work.
use super::{CLEANUP, Ready, inner, window};
use crate::{
    config::{Config, Target},
    external::{self, Request},
    signals,
    state::{
        self, Lock, RunMeta, RunState, State,
        ci::{Event, Reservation},
    },
    time,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

struct Owner<'a> {
    cfg: &'a Config,
    state: &'a State,
    name: &'a str,
    target: &'a Target,
    once: bool,
    original: Vec<u8>,
    stopped: AtomicBool,
}

pub(crate) fn serve(cfg: &Config, state: &State, name: &str, once: bool) -> Result<i32> {
    let original = fs::read(&cfg.path)?;
    let mut current = Config::parse(std::str::from_utf8(&original)?)?;
    current.path.clone_from(&cfg.path);
    let cfg = &current;
    let target = cfg.target(name)?;
    ensure!(target.warm > 0, "set warm on an external machine target first");
    ensure!(crate::identity::agent::current(state)?.is_none(), "only a member may start a warm pool");
    let _guard = state.try_lock(&format!("warm-{name}.lock"))?.context("warm pool already supervised")?;
    let owner = Owner { cfg, state, name, target, once, original, stopped: AtomicBool::new(false) };
    thread::scope(|scope| -> Result<()> {
        let mut workers = Vec::new();
        for slot in 1..=target.warm {
            let owner = &owner;
            workers.push(
                thread::Builder::new()
                    .name(format!("warm-{slot}"))
                    .spawn_scoped(scope, move || {
                        let result = owner.maintain(slot);
                        if result.is_err() {
                            owner.stopped.store(true, Ordering::Release);
                        }
                        result
                    })
                    .inspect_err(|_| owner.stopped.store(true, Ordering::Release))?,
            );
        }
        for worker in workers {
            worker.join().map_err(|_| anyhow::anyhow!("warm pool thread stopped"))??;
        }
        Ok(())
    })?;
    Ok(0)
}

impl Owner<'_> {
    fn stop(&self) -> bool {
        self.stopped.load(Ordering::Acquire) || signals::stopping()
    }

    fn maintain(&self, slot: u32) -> Result<()> {
        while !self.stop() {
            ensure!(fs::read(&self.cfg.path)? == self.original, "pool configuration changed, restart xt warm");
            let t = self.target;
            let now = time::now_s();
            let end = window(t.warm_hours.as_deref(), now)?;
            if let Some(until) = end
                && until - now >= 120
                && self.state.hold_reason(self.name).is_none()
            {
                if let Some((mut meta, _owner, mut lock)) = self.reserve(slot, until)? {
                    let result = self.rent(&meta, until);
                    let outcome = if result.is_ok() { RunState::Done } else { RunState::Failed };
                    self.state.record_ci(&meta.id, Event::Finished(outcome, None))?;
                    let dispatch = self.state.dispatch(&meta.id)?.context("missing warm rental dispatch")?;
                    let Some(seconds) = dispatch.seconds() else {
                        if let Err(e) = result {
                            eprintln!("xt: {e:#}");
                        }
                        anyhow::bail!("warm rental {} still reserved, check xt reconcile {}", meta.id, meta.id);
                    };
                    self.state.settle_ci(&meta, meta.ci.as_ref().context("missing warm reservation")?, seconds)?;
                    self.state.transition(&mut meta, outcome, |_| Ok(()))?;
                    lock.clear_note()?;
                    crate::reap::retire_orphans(self.state, &meta)?;
                    eprintln!("xt: warm {} slot {slot} settled {}s for {}", self.name, seconds, meta.id);
                    result?;
                    if self.once {
                        return Ok(());
                    }
                } else if self.once {
                    anyhow::bail!(
                        "{} slot {slot} unavailable or insufficient included minutes for warm pool",
                        self.name
                    )
                }
            } else if self.once {
                anyhow::bail!("{} held or outside warm hours", self.name)
            }
            // Avoid tight retries against a busy slot or an exhausted account.
            for _ in 0..20 {
                if self.stop() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(250));
            }
        }
        Ok(())
    }

    fn reserve(&self, slot: u32, until: u64) -> Result<Option<(RunMeta, Lock, Lock)>> {
        let (name, t, state) = (self.name, self.target, self.state);
        ensure!(fs::read(&self.cfg.path)? == self.original, "pool configuration changed, restart xt warm");
        crate::billing::refresh(self.cfg, state, std::iter::once(&name.to_owned()), false)?;
        let _q = state.queue_lock()?;
        // A real waiting command has first refusal on any cold slot.
        if self.stop()
            || state.hold_reason(name).is_some()
            || state.tickets()?.iter().any(|w| w.eligible.iter().any(|n| n == name))
        {
            return Ok(None);
        }
        let v =
            crate::run::views(self.cfg, state)?.into_iter().find(|v| v.name == name).context("missing warm target")?;
        if !v.policy.free.contains(&slot) {
            return Ok(None);
        }
        let now = time::now_s();
        let limit = v.job_max_secs.context("missing rental maximum")?.min(until.saturating_sub(now));
        if limit < 120 {
            return Ok(None);
        }
        let mut reservation = Reservation::new(name, t);
        let units = reservation.units(limit);
        let available = v.minutes_left.context("missing provider allowance")?;
        if !available.is_finite() || !units.is_finite() || units > available {
            return Ok(None);
        }
        reservation.charge = Some(state::budget::Charge::quote(available, 0, units));
        let Some(mut lock) = state.try_slot(name, slot)? else { return Ok(None) };
        if !lock.note()?.is_empty() {
            // No network recovery while holding queue.lock.
            let note = lock.note()?;
            let id =
                note.split_whitespace().nth(1).filter(|v| crate::config::valid_name(v)).context("invalid slot note")?;
            if state.read_meta(id)?.is_live() {
                return Ok(None);
            }
        }
        let (id, owner) = state.reserve_run()?;
        let mut meta = RunMeta {
            id,
            pid: std::process::id(),
            created: now,
            created_us: Some(time::now_us()),
            workspace: "warm-pool".into(),
            command: format!("xt warm {name}"),
            no_source: true,
            warm_pool: true,
            account: state::budget::account(self.cfg, state, None)?,
            ..Default::default()
        };
        state.create_run(&meta)?;
        // Write the outer slot note before publishing the charge. A crash
        // before dispatch cannot leave an untracked resource.
        lock.write_note(&format!("{} {} {now}\n", meta.pid, meta.id))?;
        state.transition(&mut meta, RunState::Running, |m| {
            state.record_ci(&m.id, Event::Prepare)?;
            m.started = Some(now);
            m.started_us = Some(time::now_us());
            m.limit_secs = Some(limit);
            m.target = Some(name.to_owned());
            m.slot = Some(slot);
            m.ci = Some(reservation);
            m.execution = Some(state::Execution::for_target(t));
            Ok(())
        })?;
        Ok(Some((meta, owner, lock)))
    }

    fn rent(&self, meta: &RunMeta, until: u64) -> Result<()> {
        let req =
            Request { target: self.target, target_name: self.name, state: self.state, id: &meta.id, deadline: None };
        let (_remote, external::Rental(claim, heartbeat), endpoint) = external::acquire(&req)?;
        let ready = Ready { parent: meta.id.clone(), until: until.min(claim.expires_at), endpoint, binding: None };
        let result = self.listen(meta, &ready);
        // On a monitoring error fail closed. Fence borrowing and wait
        // out any current user before attempting provider cleanup.
        let _fence = if result.is_err() {
            let guard = self.state.lock(&format!("runs/{}/borrow.lock", meta.id))?;
            let path = self.state.run_dir(&meta.id).join("ready.json");
            if path.try_exists()? {
                fs::remove_file(path)?;
            }
            Some(guard)
        } else {
            None
        };
        drop(heartbeat);
        external::release(&req, &claim)?;
        result
    }

    fn listen(&self, meta: &RunMeta, ready: &Ready) -> Result<()> {
        let state = self.state;
        let id = &meta.id;
        let slot = meta.slot.context("missing slot")?;
        ready.save(state)?;
        eprintln!("xt: warm {} slot {slot} ready, rental {id} until {}", self.name, ready.until);
        loop {
            let now = time::now_s();
            let mut retire = self.stop()
                || state.run_dir(id).join("retire").exists()
                || ready.until <= now + CLEANUP
                || state.hold_reason(self.name).is_some()
                || fs::read(&self.cfg.path).ok().as_ref() != Some(&self.original);
            if retire && !state.run_dir(id).join("retire").exists() {
                // Stop new borrowers even if the current command hasn't
                // released the lock yet. Let that command finish.
                fs::write(state.run_dir(id).join("retire"), [])?;
            }
            // Keep the lock free during filesystem scans so status and
            // admission never mistake routine monitoring for a busy slot.
            if !retire {
                let current = Ready::load(state, id)?;
                let waiting = state.tickets()?;
                if let Some(first) = waiting.iter().find(|w| w.eligible.iter().any(|n| n == self.name)) {
                    retire = !current.fits(&first.workspace, first.demand.principal.as_ref(), first.timeout_secs, now);
                }
            }
            let dirty = fs::metadata(state.run_dir(id).join("borrow.lock")).is_ok_and(|m| m.len() > 0);
            if (retire || dirty)
                && let Some(lock) = inner(state, id)?
            {
                // A nonempty note with a free lock means a client disappeared
                // or could not prove that its remote process group exited.
                let lost = !lock.note()?.is_empty();
                if retire || lost {
                    fs::remove_file(state.run_dir(id).join("ready.json"))?;
                    ensure!(!lost, "unconfirmed command retired warm rental {id}");
                    return Ok(());
                }
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
}
