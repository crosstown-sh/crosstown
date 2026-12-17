//! One-shot SSH endpoint. The slot lock belongs to the supervisor, never
//! to a saved PID. Cancellation requests are addressed by run ID.
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        io::AsRawFd,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::sleep,
    time::{Duration, Instant},
};

use crosstown::software;
use crosstown::{capacity, worker_container, worker_queue, worker_vm};
#[path = "../cgroup.rs"]
mod cgroup;
mod editor;
mod lease;
mod pack;
mod supervisor;
mod terminal;

const WAIT: Duration = Duration::from_millis(40);
use crosstown::WORKER_PROTOCOL as PROTOCOL;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    guest: Option<worker_container::Guest>,
    vm: Option<worker_vm::Offer>,
    #[serde(default)]
    toolchains: Vec<software::managed::Offer>,
    #[serde(default)]
    fetch: Vec<String>,
    #[serde(default)]
    results: crosstown::results::Spec,
    lease: Option<String>,
    turn: Option<String>,
    lease_demand: Option<worker_queue::JobDemand>,
    #[serde(default)]
    session: bool,
    #[serde(default)]
    ports: Vec<u16>,
    #[serde(default)]
    share: Vec<String>,
    #[serde(default)]
    reuse: bool,
    tool: Option<String>,
    directory: String,
    setup: String,
    command: String,
    env: String,
    commit: String,
    #[serde(default)]
    no_source: bool,
    timeout_ms: Option<u64>,
    cache_key: Option<String>,
}

struct Slot {
    work: PathBuf,
    workspace: String,
    number: u32,
    id: String,
}

fn safe(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('.') && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn marker(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    file.write_all(text.as_bytes())?;
    fs::rename(tmp, path)?;
    Ok(())
}

fn lock(file: &File) -> Result<bool> {
    // SAFETY: file stays open while flock runs.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::WouldBlock { Ok(false) } else { Err(e.into()) }
}

struct Private(PathBuf);

impl Private {
    fn create(path: PathBuf, req: &Request) -> Result<Self> {
        fs::DirBuilder::new().mode(0o700).create(&path).context("can't create private run directory")?;
        let private = Self(path);
        marker(&private.0.join("owner"), "xtd-1")?;
        for (name, text) in
            [("env", req.env.as_str()), ("setup", &req.setup), ("setup-env", ""), ("command", &req.command)]
        {
            let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(private.0.join(name))?;
            file.write_all(text.as_bytes())?;
        }
        Ok(private)
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Slot {
    fn dir(&self) -> PathBuf {
        self.work.join("run")
    }
    fn file(&self, ext: &str) -> PathBuf {
        self.dir().join(format!("{}.{ext}", self.number))
    }
    fn cancel_path(&self, id: &str) -> PathBuf {
        self.dir().join(format!("cancel-{id}"))
    }
    fn guest(&self, id: &str) -> PathBuf {
        self.dir().join(format!("guest-{}-{id}", self.number))
    }
    fn private(&self, id: &str) -> PathBuf {
        self.dir().join(format!("private-{id}"))
    }
    fn current(&self) -> Result<Option<String>> {
        match fs::read_to_string(self.file("run")) {
            Ok(s) => {
                ensure!(safe(s.trim()), "invalid run identifier");
                Ok(Some(s.trim().to_owned()))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn open_lock(&self) -> Result<File> {
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.file("lock"))?)
    }

    // A free lock is necessary, but not sufficient after an unclean exit.
    // Never signal a group from disk, even if it appears to be alive.
    fn verify_quiet(&self) -> Result<()> {
        match fs::read_to_string(self.file("pgid")) {
            Ok(s) if !s.trim().is_empty() => {
                let pid = s.trim().parse::<i32>()?;
                ensure!(pid > 1 && supervisor::gone(pid), "slot still has a process group without its supervisor");
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => (),
        }
        Ok(())
    }

    fn verify_idle(&self) -> Result<()> {
        let current = self.current()?;
        if let Some(id) = &current {
            worker_container::recover(&self.work, &self.guest(id))?;
        }
        // Removing a guest can release an orphaned attachment client in
        // the worker cgroup. Check both before allowing any new launch.
        cgroup::verify_idle(&self.file("cgroup"))?;
        self.verify_quiet()?;
        if let Some(id) = current {
            let path = self.private(&id);
            if path.try_exists()? {
                ensure!(fs::read_to_string(path.join("owner"))? == "xtd-1", "unverified run directory");
                fs::remove_dir_all(path)?;
            }
        }
        Ok(())
    }

    fn acquire(&self, deadline: Option<Instant>, stop: &AtomicBool) -> Result<File> {
        let file = self.open_lock()?;
        let mut asked = None;
        let queued = self.work.join("queue.toml").try_exists()?;
        let until = Instant::now() + Duration::from_secs(15);
        while !lock(&file)? {
            ensure!(Instant::now() < until && deadline.is_none_or(|d| Instant::now() < d), "slot is still held");
            ensure!(!stop.load(Ordering::Relaxed), "stopped waiting for slot");
            ensure!(!self.cancel_path(&self.id).try_exists()?, "cancelled waiting for slot");
            if !queued
                && let Some(old) = self.current()?
                && fs::read_to_string(self.file("disconnected")).is_ok_and(|id| id == old)
            {
                ensure!(old != self.id, "run is already active");
                if asked.is_none() {
                    eprintln!("xt: slot {} still had run {old}; ending it", self.number);
                    let mut log = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .mode(0o600)
                        .open(self.dir().join("takeovers.log"))?;
                    writeln!(log, "slot {}: {old} ended by {}", self.number, self.id)?;
                    marker(&self.cancel_path(&old), &old)?;
                    asked = Some(old);
                } else {
                    ensure!(asked.as_ref() == Some(&old), "slot changed owners while waiting");
                }
            }
            sleep(WAIT);
        }
        self.verify_idle()?;
        Ok(file)
    }

    fn cancel(&self) -> Result<()> {
        marker(&self.cancel_path(&self.id), &self.id)?;
        let until = Instant::now() + Duration::from_secs(15);
        let file = self.open_lock()?;
        loop {
            if self.current()?.as_deref() != Some(&self.id) {
                ensure!(!self.private(&self.id).try_exists()?, "run directory remains");
                return Ok(());
            }
            if lock(&file)? {
                self.verify_idle()?;
                return Ok(());
            }
            if lease::cancelled(self)? {
                return Ok(());
            }
            ensure!(Instant::now() < until, "supervisor hasn't confirmed cleanup");
            sleep(WAIT);
        }
    }

    fn status(&self) -> Result<()> {
        if let Ok(receipt) = fs::read_to_string(self.dir().join(format!("receipt-{}", self.id))) {
            let value: serde_json::Value = serde_json::from_str(&receipt)?;
            ensure!(value["run"] == self.id, "wrong run receipt");
            println!("exit {}\n{receipt}", value["exit"].as_i64().context("missing exit")?);
            return Ok(());
        }
        let exit = fs::read_to_string(self.file("exit")).unwrap_or_default();
        if let Some(code) = exit.strip_prefix(&format!("{} ", self.id)) {
            let code = code.trim().parse::<i32>()?;
            let usage: serde_json::Value = serde_json::from_slice(&fs::read(self.file("usage"))?)?;
            ensure!(usage["run"] == self.id && usage["exit"] == code, "wrong usage receipt");
            println!("exit {code}\n{usage}");
        } else if self.current()?.as_deref() == Some(&self.id) && !lock(&self.open_lock()?)? {
            println!("running");
        } else {
            println!("unknown");
        }
        Ok(())
    }

    fn run_guest(
        &self,
        req: &Request,
        guest: &worker_container::Guest,
        stop: &AtomicBool,
        deadline: Option<Instant>,
        receipt: &Path,
        confirm: impl FnOnce() -> Result<()>,
    ) -> Result<i32> {
        let dir = self.guest(&self.id);
        let repo = self.work.join(format!("{}.git", self.workspace));
        let task = worker_container::Task {
            work: &self.work,
            dir: &dir,
            guest,
            run: &self.id,
            workspace: &self.workspace,
            source: (!req.no_source).then_some((repo.as_path(), req.commit.as_str())),
            rel: &req.directory,
            env: &req.env,
            setup: &req.setup,
            line: &req.command,
            deadline,
        };
        let result = task.execute(
            || stop.load(Ordering::Relaxed) || self.cancel_path(&self.id).try_exists().unwrap_or(true),
            |cmd| {
                confirm()?;
                supervisor::run(cmd, self, stop, deadline, false, None, None)
            },
        );
        if !req.no_source {
            let _ = pack::transfer("unpin", &self.work, &self.workspace, &self.id, &req.commit);
        }
        let result = result.and_then(|mut usage| {
            let code = usage["exit"].as_i64().context("missing container exit")? as i32;
            let src = dir.join("sandbox/src");
            if req.no_source {
                usage["no_source"] = true.into();
            }
            if req.results.enabled() {
                match crosstown::results::stage_remote(&src, &req.directory, &self.dir(), &req.results, &self.id, code)
                {
                    Ok(()) => usage["results"] = true.into(),
                    Err(e) => eprintln!("xt: could not stage results: {e:#}"),
                }
            }
            if !req.fetch.is_empty() {
                let path = self.dir().join(format!("guest-files-{}.zip", self.id));
                match worker_container::stage(&src, &req.directory, &req.fetch, &path) {
                    Ok(()) => usage["guest-files"] = true.into(),
                    Err(e) => eprintln!("xt: could not stage guest files: {e:#}"),
                }
            }
            Ok((code, usage))
        });
        worker_container::recover(&self.work, &dir)?;
        self.finish_guest(receipt, result?)
    }
    fn finish_guest(&self, receipt: &Path, (code, usage): (i32, serde_json::Value)) -> Result<i32> {
        marker(&self.file("pgid"), "")?;
        marker(&self.file("usage"), &usage.to_string())?;
        marker(receipt, &usage.to_string())?;
        marker(&self.file("exit"), &format!("{} {code}\n", self.id))?;
        let _ = fs::remove_file(self.cancel_path(&self.id));
        Ok(code)
    }

    fn run(&self, mode: &str) -> Result<i32> {
        let offer = mode == "offer";
        let tty = mode == "terminal";
        let stop = Arc::new(AtomicBool::new(false));
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            signal_hook::flag::register(sig, stop.clone())?;
        }
        let mut input = Vec::new();
        io::stdin().lock().take(16 << 20).read_until(0, &mut input)?;
        ensure!(input.pop() == Some(0), "incomplete run request");
        let (launch, body) = worker_queue::Launch::command(mode, &self.workspace, self.number, &self.id, &input)?;
        let req: Request = serde_json::from_slice(body)?;
        ensure!(
            req.toolchains.is_empty() || (!offer && req.guest.is_none() && req.vm.is_none()),
            "invalid managed tool request"
        );
        ensure!(req.guest.is_some() == (mode == "run-container"), "wrong container operation");
        ensure!(req.vm.is_some() == (mode == "run-vm"), "wrong VM operation");
        if req.guest.is_some() || req.vm.is_some() {
            ensure!(
                req.lease.is_none() && req.lease_demand.is_none() && req.cache_key.is_none() && req.fetch.len() <= 2048,
                "invalid worker guest request"
            );
        } else {
            ensure!(req.fetch.is_empty(), "unexpected worker outputs");
        }
        if req.no_source {
            ensure!(
                req.commit.is_empty() && req.directory.is_empty() && !offer && !req.reuse && req.cache_key.is_none(),
                "invalid no-source request"
            );
        } else {
            ensure!(
                matches!(req.commit.len(), 40 | 64) && req.commit.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid commit"
            );
        }
        ensure!(
            !Path::new(&req.directory).is_absolute() && !req.directory.split('/').any(|p| p == ".."),
            "invalid directory"
        );
        if let Some(key) = &req.cache_key {
            ensure!(key.len() == 64 && key.bytes().all(|v| v.is_ascii_hexdigit()), "invalid cache key");
        }
        ensure!(if offer { req.tool.as_deref().is_some_and(safe) } else { req.tool.is_none() }, "invalid offer");
        let mut deadline = req
            .timeout_ms
            .map(|ms| Instant::now().checked_add(Duration::from_millis(ms)).context("invalid timeout"))
            .transpose()?;
        ensure!(!req.reuse || req.lease.is_some(), "missing lease for checkout reuse");
        ensure!((!tty || req.lease.is_some()) && (!req.session || tty), "terminal requires a lease");
        ensure!(req.ports.is_empty() || (req.session && !req.ports.contains(&0)), "invalid session ports");
        let direct_session = req.session && std::env::var_os("XT_DIRECT_CALLER").is_some();
        ensure!(req.share.is_empty() || direct_session, "sharing requires a direct session");
        req.results.validate_worker(&self.work, &self.id)?;
        let mut reservation = None;
        let _lease_usage;
        let _lock;
        let _active;
        let (queued, binding);
        _lock = if let Some(id) = &req.lease {
            ensure!(!offer && safe(id), "invalid leased request");
            let guard = lease::CommandGuard::take(self, id)?;
            let end = guard.deadline()?;
            deadline = Some(deadline.map_or(end, |d| d.min(end)));
            if req.reuse {
                ensure!(
                    fs::read_to_string(self.file("lease-tree"))? == format!("{id} {}", req.commit),
                    "lease checkout unavailable, use --sync"
                );
            }
            _lease_usage = worker_queue::leased(&self.work, &launch, guard.binding(), req.lease_demand)?;
            queued = _lease_usage.is_some();
            binding = guard.binding().cloned();
            reservation = Some(guard);
            marker(&self.file("leased-run"), &self.id)?;
            None
        } else {
            let lock = self.acquire(deadline, &stop)?;
            _active = worker_queue::claim(&self.work, &launch, req.turn.as_deref())?;
            queued = _active.is_some();
            binding = _active.as_ref().and_then(|a| a.binding.clone());
            Some(lock)
        };

        ensure!(self.current()?.as_deref() != Some(&self.id), "refusing to repeat a run");
        let receipt = self.dir().join(format!("receipt-{}", self.id));
        ensure!(!receipt.try_exists()?, "refusing to repeat a finished run");
        let cancel = self.cancel_path(&self.id);
        marker(&self.file("disconnected"), "")?;
        marker(&self.file("cache"), "")?;
        marker(&self.file("workspace"), &self.workspace)?;
        marker(&self.file("run"), &self.id)?;
        marker(&self.file("exit"), "")?;
        if cancel.try_exists()? || stop.load(Ordering::Relaxed) {
            return Ok(130);
        }
        let confirm = || launch.confirm(&self.work, queued, binding.as_ref());
        if let Some(guest) = &req.guest {
            return self.run_guest(&req, guest, &stop, deadline, &receipt, confirm);
        }
        if let Some(vm) = &req.vm {
            let repo = self.work.join(format!("{}.git", self.workspace));
            let task = worker_vm::Task {
                work: &self.work,
                offer: vm,
                run: &self.id,
                workspace: &self.workspace,
                source: (!req.no_source).then_some((repo.as_path(), req.commit.as_str())),
                rel: &req.directory,
                env: &req.env,
                setup: &req.setup,
                line: &req.command,
                deadline,
                results: &req.results,
                fetch: &req.fetch,
            };
            let result = task.execute(stop, &cancel, confirm);
            if !req.no_source {
                let _ = pack::transfer("unpin", &self.work, &self.workspace, &self.id, &req.commit);
            }
            return self.finish_guest(&receipt, result?);
        }
        let private = Private::create(self.private(&self.id), &req)?;
        if !req.toolchains.is_empty() {
            let path = software::managed::prepare(&self.work, &private.0, &req.toolchains, deadline, || {
                stop.load(Ordering::Relaxed) || cancel.try_exists().unwrap_or(true)
            })?;
            OpenOptions::new().append(true).open(private.0.join("env"))?.write_all(path.as_bytes())?;
            confirm()?;
        }
        let mut cmd = Command::new("bash");
        cmd.env_remove("XT_DIRECT_CALLER");
        cmd.args(["-c", include_str!("worker.sh"), "xtd-worker"])
            .arg(self.work.join(format!("{}.git", self.workspace)))
            .arg(self.work.join(&self.workspace).join(format!("s{}", self.number)))
            .arg(&req.commit)
            .arg(&self.id)
            .arg(if req.directory.is_empty() { "." } else { &req.directory })
            .arg(&private.0)
            .arg(req.tool.as_deref().unwrap_or(""))
            .arg(if req.no_source {
                "machine"
            } else if req.reuse {
                "reuse"
            } else {
                "checkout"
            })
            .arg(self.file("lease-tree"))
            .arg(req.lease.as_deref().unwrap_or(""))
            .arg(if tty { "tty" } else { "" })
            .stdin(Stdio::null());
        let mut terminal = if tty {
            let session = if direct_session {
                let binding =
                    reservation.as_ref().and_then(lease::CommandGuard::binding).context("missing session binding")?;
                Some(terminal::Session::new(self, binding, req.lease.as_deref().context("missing lease")?, req.share)?)
            } else {
                None
            };
            Some(terminal::Host::open(self, &mut cmd, &req.ports, session.as_ref())?)
        } else {
            cmd.process_group(0);
            None
        };
        let outcome = supervisor::run(cmd, self, &stop, deadline, offer, reservation.as_ref(), terminal.as_mut());
        if let Some(mut terminal) = terminal {
            terminal.finish()?;
        }
        drop(private);
        ensure!(!self.private(&self.id).try_exists()?, "run directory remains");
        let code = outcome?;
        if let Some(key) = &req.cache_key
            && !matches!(code, 124 | 125 | 130)
        {
            marker(&self.file("cache"), key)?;
        }
        marker(&self.file("pgid"), "")?;
        marker(&self.file("exit"), &format!("{} {code}\n", self.id))?;
        let mut usage: serde_json::Value = serde_json::from_slice(&fs::read(self.file("usage"))?)?;
        if req.no_source {
            usage["no_source"] = true.into();
        }
        if !req.toolchains.is_empty() {
            usage["toolchains"] = serde_json::to_value(&req.toolchains)?;
        }
        let tree = if req.no_source { "none" } else { &req.commit };
        if let Some(id) = &req.lease
            && fs::read_to_string(self.file("lease-tree")).is_ok_and(|s| s == format!("{id} {tree}"))
        {
            if !req.no_source {
                usage["lease_tree"] = req.commit.into();
            }
            usage["lease"] = id.as_str().into();
        }
        if req.results.enabled() {
            let root = self.work.join(&self.workspace).join(format!("s{}", self.number)).join(if req.no_source {
                "machine"
            } else {
                "src"
            });
            // This checkout is still locked. Save results by run identity so
            // a later checkout cannot substitute its reports during delivery.
            match crosstown::results::stage_remote(&root, &req.directory, &self.dir(), &req.results, &self.id, code) {
                Ok(()) => usage["results"] = true.into(),
                Err(e) => eprintln!("xt: could not stage results: {e:#}"),
            }
        }
        if tty {
            usage["terminal_bytes"] = terminal::length(self)?.into();
        }
        marker(&receipt, &usage.to_string())?;
        if let Some(guard) = &mut reservation {
            guard.finish(req.session)?;
        }
        let _ = fs::remove_file(cancel);
        Ok(code)
    }
}

fn dispatch() -> Result<i32> {
    if let Some(result) = crosstown::local_endpoint() {
        return result;
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["vm-guest", "--stdio"] {
        return crosstown::vm_guest();
    }
    if args == ["--build-info"] {
        // A single contiguous record survives symbol stripping. Keep the
        // normal --version output stable for existing release checks.
        const BUILD: &str = concat!(
            "crosstown/xtd-build/v1 ",
            env!("XT_WORKER_OS"),
            " ",
            env!("XT_WORKER_ARCH"),
            " ",
            env!("XT_WORKER_PROTOCOL"),
            " ",
            env!("CARGO_PKG_VERSION"),
            "\n"
        );
        io::stdout().write_all(BUILD.as_bytes())?;
        return Ok(0);
    }
    if args == ["--version"] {
        println!("xtd {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if let Some(version) = args.first().filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())) {
        ensure!(version == PROTOCOL, "client protocol {version}, xtd requires {PROTOCOL}");
    }
    if args.first().is_some_and(|a| a == "worker") {
        use clap::Parser;
        #[derive(Parser)]
        #[command(bin_name = "xtd worker", about = "Manage a shared queue on this worker")]
        struct Worker {
            #[arg(value_enum)]
            action: worker_queue::Control,
            /// Absolute path containing the worker's queue.toml
            directory: PathBuf,
        }
        let Worker { action, directory } = Worker::parse_from(args);
        let status = worker_queue::control(&directory, action, |number| {
            let slot = Slot { work: directory.clone(), workspace: String::new(), number, id: String::new() };
            cgroup::check_idle(&slot.file("cgroup"), false)?;
            if let Some(id) = slot.current()? {
                ensure!(!slot.guest(&id).try_exists()?, "worker container pending cleanup");
            }
            slot.verify_quiet()
        })?;
        println!("{status}");
        return Ok(0);
    }
    if let [version, mode, _root] = args.as_slice()
        && version == PROTOCOL
        && mode == "version"
    {
        println!("{}", crosstown::helper_version(&std::env::current_exe()?)?);
        return Ok(0);
    }
    if let [version, mode, root, image] = args.as_slice()
        && version == PROTOCOL
        && mode == "vm-check"
    {
        println!("{}", serde_json::to_string(&worker_vm::probe(Path::new(root), image)?)?);
        return Ok(0);
    }
    if let [version, mode, root, image] = args.as_slice()
        && version == PROTOCOL
        && matches!(mode.as_str(), "container-check" | "container-plan")
    {
        println!(
            "{}",
            serde_json::to_string(&worker_container::probe(Path::new(root), image, mode == "container-plan")?)?
        );
        return Ok(0);
    }
    if let [version, mode, root, workspace] = args.as_slice()
        && version == PROTOCOL
        && mode == "base"
    {
        pack::base(Path::new(root), workspace)?;
        return Ok(0);
    }
    if let [version, mode, root, workspace, id, commit] = args.as_slice()
        && version == PROTOCOL
        && matches!(mode.as_str(), "pack" | "unpin")
    {
        pack::transfer(mode, Path::new(root), workspace, id, commit)?;
        return Ok(0);
    }
    if let [version, mode, root, rest @ ..] = args.as_slice()
        && version == PROTOCOL
        && matches!(mode.as_str(), "sessions" | "attach" | "restore" | "ssh" | "ssh-once")
    {
        return match (mode.as_str(), rest) {
            ("ssh" | "ssh-once", [id]) if safe(id) => editor::serve(Path::new(root), id, mode == "ssh-once"),
            ("sessions", []) => terminal::sessions(Path::new(root), None, None),
            ("attach", [lease]) if safe(lease) => terminal::sessions(Path::new(root), Some(lease), None),
            ("restore", [lease, rows, cols]) if safe(lease) => {
                terminal::sessions(Path::new(root), Some(lease), Some((rows.parse()?, cols.parse()?)))
            }
            _ => bail!("expected a session lease ID"),
        };
    }
    if let [version, mode, root, target, proof @ ..] = args.as_slice()
        && version == PROTOCOL
        && mode == "wake"
    {
        let sent = worker_queue::wake(Path::new(root), target, proof)?;
        println!("{}", if sent { "sent" } else { "shared" });
        return Ok(0);
    }
    if let [version, mode, root, target, fingerprint] = args.as_slice()
        && version == PROTOCOL
        && mode == "roster"
    {
        worker_queue::roster(Path::new(root), target, fingerprint)?;
        return Ok(0);
    }
    if let [version, mode, root] = args.as_slice()
        && version == PROTOCOL
        && matches!(mode.as_str(), "queue" | "queue-signed")
    {
        worker_queue::serve(Path::new(root), mode == "queue-signed")?;
        return Ok(0);
    }
    if let [version, mode, root, count, rest @ ..] = args.as_slice()
        && version == PROTOCOL
        && matches!(mode.as_str(), "probe" | "inventory" | "managed-inventory")
    {
        let work = Path::new(root);
        let count = count.parse::<u32>()?;
        ensure!(work.is_absolute() && (1..=65536).contains(&count), "invalid capacity request");
        use software::Scan;
        let scan = match (mode.as_str(), rest) {
            ("probe", []) => Scan::Capacity,
            ("inventory" | "managed-inventory", []) => Scan::Full,
            ("inventory", [names]) => Scan::selected(names)?,
            ("managed-inventory", [names]) => Scan::managed(names)?,
            _ => bail!("invalid software probe"),
        };
        let queue = match worker_queue::summary(work) {
            Ok(summary) => summary,
            Err(_) => {
                // Policy and identity paths belong to the worker. Don't return
                // their contents (including TOML excerpts) to probing clients.
                eprintln!("xtd: cannot read worker queue, check queue.toml, queue state and worker identity");
                return Ok(worker_queue::POLICY_ERROR);
            }
        };
        let isolated = queue.as_ref().is_some_and(|q| !q.minimum_runtime.host());
        let mut inventory = if isolated { None } else { scan.inventory(Some(work))? };
        if mode == "managed-inventory"
            && let Some(inv) = &mut inventory
        {
            software::managed::advertise(work, inv, None)?;
        }
        let mut slots = Vec::new();
        for number in 1..=count {
            let slot = Slot { work: work.into(), workspace: String::new(), number, id: String::new() };
            // Don't race the handoff. The queue tracks offered slots separately.
            let busy =
                !queue.as_ref().is_some_and(|q| q.offered.binary_search(&number).is_ok()) && !lock(&slot.open_lock()?)?;
            let workspace = fs::read_to_string(slot.file("workspace")).ok();
            let cache_key = fs::read_to_string(slot.file("cache"))
                .ok()
                .filter(|v| v.len() == 64 && v.bytes().all(|c| c.is_ascii_hexdigit()));
            slots.push(capacity::SlotReading {
                slot: number,
                busy,
                workspace: workspace.filter(|_| !isolated),
                cache_key: cache_key.filter(|_| !isolated),
            });
        }
        let mut reading = capacity::read(work, slots)?;
        reading.software = inventory;
        reading.worker_queue = queue;
        println!("{}", serde_json::to_string(&reading)?);
        return Ok(0);
    }
    if let [version, mode, dir, patterns @ ..] = args.as_slice()
        && version == PROTOCOL
        && mode == "fetch"
    {
        ensure!(
            Path::new(dir).is_absolute()
                && patterns.iter().all(|p| !p.starts_with('/') && !p.split('/').any(|part| part == "..")),
            "invalid fetch path"
        );
        return Err(Command::new("bash")
            .args(["-c", include_str!("../kind/xt-run.sh"), "xtd", "fetch", dir])
            .args(patterns)
            .exec()
            .into());
    }
    if let [version, mode, work, workspace, number, id, dir, patterns @ ..] = args.as_slice()
        && version == PROTOCOL
        && mode == "outputs"
    {
        ensure!(Path::new(work).is_absolute() && safe(workspace) && safe(id), "invalid output request");
        let slot = Slot { work: work.into(), workspace: workspace.clone(), number: number.parse()?, id: id.clone() };
        let guard = slot.open_lock()?;
        ensure!(
            slot.number > 0
                && lock(&guard)?
                && slot.current()?.as_ref() == Some(id)
                && slot.dir().join(format!("receipt-{id}")).is_file(),
            "checkout no longer available"
        );
        let root = slot.work.join(workspace).join(format!("s{}", slot.number)).join("src");
        crosstown::send_outputs(&root, dir, patterns)?;
        return Ok(0);
    }
    if let [version, mode, work, workspace, number, id, ttl, idle, extra @ ..] = args.as_slice()
        && version == PROTOCOL
        && matches!(mode.as_str(), "reserve" | "keep" | crosstown::worker_queue::STREAM_RESERVE)
    {
        let slot = Slot { work: work.into(), workspace: workspace.clone(), number: number.parse()?, id: id.clone() };
        ensure!(slot.work.is_absolute() && safe(workspace) && safe(id) && slot.number > 0, "invalid reservation");
        ensure!(extra.len() <= 2, "invalid reservation");
        let turn = extra.first().map(String::as_str);
        let signature = extra.get(1).map(String::as_str);
        if mode == "reserve" {
            lease::reserve(&slot, ttl, idle, turn, signature)?;
        } else {
            lease::keep(&slot, ttl.parse()?, idle.parse()?, turn, signature, mode != "keep")?;
        }
        return Ok(0);
    }
    if let [version, mode, work, workspace, number, id, offset] = args.as_slice()
        && version == PROTOCOL
        && matches!(mode.as_str(), "follow" | "port")
    {
        let slot = Slot { work: work.into(), workspace: workspace.clone(), number: number.parse()?, id: id.clone() };
        ensure!(slot.work.is_absolute() && safe(workspace) && safe(id) && slot.number > 0, "invalid terminal");
        if mode == "port" {
            terminal::port(&slot, offset.parse()?)?;
        } else {
            terminal::follow(&slot, offset.parse()?)?;
        }
        return Ok(0);
    }
    let [version, mode, work, workspace, number, id] = args.as_slice() else {
        bail!("expected protocol, operation, work directory, workspace, slot and run")
    };
    ensure!(version == PROTOCOL, "client protocol {version}, xtd requires {PROTOCOL}");
    ensure!(Path::new(work).is_absolute() && safe(workspace) && safe(id), "invalid xtd request");
    let slot = Slot { work: work.into(), workspace: workspace.clone(), number: number.parse()?, id: id.clone() };
    ensure!(slot.number > 0, "invalid slot");
    match mode.as_str() {
        "run" | "offer" | "run-container" | "run-vm" => slot.run(mode),
        "results" | "results-ack" | "guest-files" | "guest-files-ack" => {
            let kind = mode.trim_end_matches("-ack");
            let limit = if kind == "results" { crosstown::results::MAX_ARCHIVE } else { worker_container::MAX_FETCH };
            let receipt: serde_json::Value =
                serde_json::from_slice(&fs::read(slot.dir().join(format!("receipt-{id}")))?)?;
            ensure!(
                receipt["run"] == *id && receipt["workspace"] == *workspace && receipt[kind] == true,
                "missing result receipt"
            );
            let path = slot.dir().join(format!("{kind}-{id}.zip"));
            if mode == kind {
                let file =
                    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
                ensure!(file.metadata()?.is_file() && file.metadata()?.len() <= limit, "invalid results file");
                io::copy(&mut file.take(limit + 1), &mut io::stdout().lock())?;
            } else if path.try_exists()? {
                fs::remove_file(path)?;
            }
            Ok(0)
        }
        "terminal" => terminal::start(&slot).map(|()| 0),
        "terminal-worker" => slot.run("terminal"),
        "terminal-ack" => terminal::acknowledge(&slot).map(|()| 0),
        "keys" | "keys-view" => terminal::input(&slot, mode == "keys-view").map(|()| 0),
        "release" => lease::release(&slot).map(|()| 0),
        "cancel" => slot.cancel().map(|()| 0),
        "status" => slot.status().map(|()| 0),
        _ => bail!("unknown xtd operation"),
    }
}

fn main() {
    let code = dispatch().unwrap_or_else(|e| {
        eprintln!("xt: {e:#}");
        125
    });
    std::process::exit(code);
}
