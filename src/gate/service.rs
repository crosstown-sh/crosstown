//! Per-login local queue only. This service never binds a network port or
//! enables sharing work with another account.
use super::{Reply, Request, available, endpoint, executable, hash, receive, uid};
use crate::{
    config::{self, Config},
    state::State,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
enum Manager {
    Launchd,
    Systemd,
}

struct Plan {
    manager: Manager,
    name: String,
    file: PathBuf,
    body: String,
    config: PathBuf,
    program: PathBuf,
}

fn path_text(path: &Path) -> Result<&str> {
    let s = path.to_str().context("service paths must be UTF-8")?;
    ensure!(path.is_absolute() && !s.contains(char::is_control), "invalid service path");
    Ok(s)
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

// Percent is a systemd unit specifier even inside a quoted value.
// ExecStart also expands dollars. Environment does not.
fn quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%")
}

impl Plan {
    fn new(manager: Manager, dir: &Path, exe: &Path, root: &Path, cfg: &Path) -> Result<Self> {
        path_text(dir)?;
        let name = format!("io.crosstown.xtd.{}", hash(root));
        let (program, state, config) = (path_text(exe)?, path_text(root)?, path_text(cfg)?);
        let (file, body) = match manager {
            Manager::Launchd => (
                dir.join(format!("{name}.plist")),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{name}</string>
<key>ProgramArguments</key><array><string>{}</string><string>serve</string><string>--persistent</string></array>
<key>EnvironmentVariables</key><dict>
<key>XT_CONFIG</key><string>{}</string>
<key>XT_STATE_DIR</key><string>{}</string>
</dict>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
</dict></plist>
"#,
                    xml(program),
                    xml(config),
                    xml(state)
                ),
            ),
            Manager::Systemd => (
                dir.join(format!("{name}.service")),
                format!(
                    r#"[Unit]
Description=Crosstown local admission

[Service]
Type=exec
ExecStart="{}" serve --persistent
Environment="XT_CONFIG={}" "XT_STATE_DIR={}"
Restart=on-failure
RestartSec=5s

[Install]
WantedBy=default.target
"#,
                    quote(program).replace('$', "$$"),
                    quote(config),
                    quote(state)
                ),
            ),
        };
        Ok(Self { manager, name, file, body, config: cfg.to_path_buf(), program: exe.to_path_buf() })
    }

    fn installed(&self) -> Result<bool> {
        let mut file =
            match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&self.file) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                result => result?,
            };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.uid() == uid()
                && meta.nlink() == 1
                && meta.mode() & 0o022 == 0
                && meta.len() == self.body.len() as u64,
            "unexpected service file at {}",
            self.file.display()
        );
        let mut body = String::new();
        (&mut file).take(meta.len() + 1).read_to_string(&mut body)?;
        ensure!(
            body == self.body,
            "service definition differs, check the executable and config paths in {}",
            self.file.display()
        );
        Ok(true)
    }

    fn write(&self) -> Result<()> {
        let dir = self.file.parent().context("missing service directory")?;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let meta = dir.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o022 == 0,
            "unsafe service directory {}",
            dir.display()
        );
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(self.body.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&self.file)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    }

    fn manage(&self, uninstall: bool) -> Result<()> {
        let run = |program: &str, args: &[&str]| -> Result<bool> {
            let output = crate::proc::output_limited(
                Command::new(program).args(args),
                None,
                Some(Instant::now() + Duration::from_secs(20)),
                true,
                1024 * 1024,
            )?;
            Ok(output.status.success())
        };
        self.request(uninstall, run)
    }

    fn request(&self, uninstall: bool, mut run: impl FnMut(&str, &[&str]) -> Result<bool>) -> Result<()> {
        let ok = match self.manager {
            Manager::Launchd => {
                let domain = format!("gui/{}", uid());
                let service = format!("{domain}/{}", self.name);
                let mut ctl = |args: &[&str]| run("/bin/launchctl", args);
                let loaded = ctl(&["print", &service])?;
                if uninstall {
                    if loaded { ctl(&["bootout", &domain, path_text(&self.file)?])? } else { ctl(&["print", &domain])? }
                } else if loaded {
                    ctl(&["kickstart", &service])?
                } else {
                    ctl(&["bootstrap", &domain, path_text(&self.file)?])?
                }
            }
            Manager::Systemd => {
                let action = if uninstall { "disable" } else { "enable" };
                let file = self.file.file_name().and_then(|n| n.to_str()).context("invalid unit path")?;
                run("/usr/bin/systemctl", &["--user", action, "--now", file])?
            }
        };
        ensure!(ok, "service manager did not confirm the change to {}", self.file.display());
        Ok(())
    }

    fn status(&self, state: &State) -> Result<Option<u32>> {
        let Some(mut s) = available(&endpoint(state)?, state)? else { return Ok(None) };
        ensure!(s.config == hash(&self.config), "another configuration is using this daemon");
        s.request(Request::Status)?;
        match receive(&mut s.stream)? {
            Reply::Status { pid, idle_seconds: 0, .. } => Ok(Some(pid)),
            Reply::Status { .. } => bail!("on-demand xtd is running, use xt daemon stop when idle and try again"),
            _ => bail!("unexpected xtd status"),
        }
    }

    fn apply(&self, state: &State, uninstall: bool, manage: impl FnOnce(bool) -> Result<()>) -> Result<()> {
        let _startup = state.try_lock("daemon-start.lock")?.context("another xtd startup is in progress")?;
        self.apply_locked(state, uninstall, manage)
    }

    fn apply_locked(&self, state: &State, uninstall: bool, manage: impl FnOnce(bool) -> Result<()>) -> Result<()> {
        let installed = self.installed()?;
        if uninstall && !installed {
            return Ok(());
        }
        let running = self.status(state)?.is_some();
        if running {
            ensure!(installed, "a foreground xtd is already running");
            if !uninstall {
                return Ok(());
            }
            // Ask the daemon itself to stop only if idle. The startup lock
            // prevents on-demand launch between this reply and removal.
            let mut session = available(&endpoint(state)?, state)?.context("xtd changed, retry removal")?;
            ensure!(session.config == hash(&self.config), "daemon changed");
            session.request(Request::Stop)?;
            ensure!(matches!(receive(&mut session.stream)?, Reply::Stopped), "xtd did not confirm shutdown");
        }
        let until = Instant::now() + super::DEADLINE;
        let owner = loop {
            if let Some(lock) = state.try_lock("daemon.lock")? {
                break lock;
            }
            ensure!(running && Instant::now() < until, "xtd still owns this queue");
            std::thread::sleep(Duration::from_millis(20));
        };
        if uninstall {
            manage(true)?;
            ensure!(self.installed()?, "service file disappeared");
            fs::remove_file(&self.file)?;
            File::open(self.file.parent().context("missing service directory")?)?.sync_all()?;
            return Ok(());
        }
        if !installed {
            self.write()?;
        }
        drop(owner);
        manage(false)?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while self.status(state)?.is_none() {
            ensure!(Instant::now() < deadline, "xtd did not start, check {}", self.file.display());
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    match path.canonicalize() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let path = std::path::absolute(path)?;
            let parent = path.parent().context("missing service path parent")?;
            Ok(absolute(parent)?.join(path.file_name().context("invalid service path")?))
        }
        result => Ok(result?),
    }
}

fn local_plan(root: &Path, uninstall: bool) -> Result<Plan> {
    let home = config::home();
    ensure!(home.is_absolute() && home != Path::new("/"), "a user home directory is required");
    let (manager, dir) = match env::consts::OS {
        "macos" => (Manager::Launchd, home.join("Library/LaunchAgents")),
        "linux" => (
            Manager::Systemd,
            env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"))
                .join("systemd/user"),
        ),
        _ => bail!("login service requires macOS or Linux"),
    };
    let config = absolute(&config::config_path())?;
    let exe = if uninstall { env::current_exe()?.canonicalize()?.with_file_name("xtd") } else { executable()? };
    let exe = crate::update::launcher(exe)?;
    Plan::new(manager, &dir, &exe, root, &config)
}

mod console;
pub(crate) use console::login_queue;

pub(crate) fn setup(print: bool, uninstall: bool) -> Result<i32> {
    if !uninstall {
        crate::shims::local(&Config::load()?)?;
    }
    let root = absolute(&State::path())?;
    let plan = local_plan(&root, uninstall)?;
    if print {
        print!("{}", plan.body);
        return Ok(0);
    }
    ensure!(uid() != 0, "use your own account for the login service");
    if uninstall && !plan.installed()? {
        println!("No matching service at {}", plan.file.display());
        return Ok(0);
    }
    let state = State::open()?;
    ensure!(root == state.root.canonicalize()?, "state directory changed");
    plan.apply(&state, uninstall, |remove| plan.manage(remove))
        .with_context(|| format!("check the login service at {}", plan.file.display()))?;
    println!(
        "{} {}",
        if uninstall { "Removed or absent" } else { "Verified persistent local queue at" },
        plan.file.display()
    );
    Ok(0)
}

#[cfg(test)]
mod tests;
