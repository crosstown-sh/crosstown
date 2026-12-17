//! Opt-in PATH interception. Never wrap a command in a shell. Only a failure
//! before the run has an owner can lead to an ungated exec.
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};

use crate::{
    classify::{self, Class},
    config::Config,
    run,
    signals::Signals,
    state::State,
};

const TOOLS: &[&str] = &[
    "cargo",
    "go",
    "swift",
    "xcodebuild",
    "xcrun",
    "gradle",
    "make",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "npx",
    "tsc",
    "jest",
    "vitest",
    "playwright",
    "pytest",
    "bazel",
];
const EXE: &str = ".xt-exec";
const SWITCH: &str = ".xt-enabled";

pub(crate) fn local(cfg: &Config) -> Result<&str> {
    let mut targets = cfg.targets.iter().filter(|(_, t)| t.in_place());
    if cfg.targets.get("here").is_some_and(|t| t.in_place()) {
        return Ok("here");
    }
    let name = targets.next().context("shims need a local target")?.0;
    ensure!(targets.next().is_none(), "name the local target for shims 'here'");
    Ok(name)
}

pub(crate) mod policy;
mod setup;
pub(crate) use setup::{Change, console, overflow, setup, switch};

pub(crate) fn is_shim(file: &Path) -> bool {
    file.read_link().is_ok_and(|p| p == Path::new(EXE))
}

fn executable(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

fn resolve(tool: &OsStr, invoked: &Path) -> Result<(PathBuf, OsString)> {
    let path = env::var_os("PATH").unwrap_or_default();
    let shim = invoked.metadata()?;
    let mut real = None;
    let mut dirs = Vec::new();
    for dir in env::split_paths(&path) {
        let file = dir.join(tool);
        if is_shim(&file) || file.metadata().is_ok_and(|m| m.dev() == shim.dev() && m.ino() == shim.ino()) {
            continue;
        }
        if real.is_none() && executable(&file) {
            // Keep symlink names intact for multicall tools such as rustup.
            real = Some(if file.is_absolute() { file } else { env::current_dir()?.join(file) });
        }
        dirs.push(dir);
    }
    Ok((real.context("no executable on PATH beyond the shim")?, env::join_paths(dirs)?))
}

fn direct(argv: &[OsString], path: &OsStr) -> i32 {
    let err = Command::new(&argv[0]).args(&argv[1..]).env("PATH", path).exec();
    eprintln!("xt: cannot execute {}: {err}", Path::new(&argv[0]).display());
    if err.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
}

pub fn intercept() -> Option<i32> {
    let mut args = env::args_os();
    let arg0 = PathBuf::from(args.next()?);
    let tool = arg0.file_name()?;
    if tool == "xt" || tool == EXE {
        return None;
    }
    let invoked = if arg0.components().count() > 1 {
        arg0.clone()
    } else {
        env::split_paths(&env::var_os("PATH")?).map(|d| d.join(tool)).find(|p| executable(p))?
    };
    if !is_shim(&invoked) {
        return None;
    }
    let (real, path) = match resolve(tool, &invoked) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("xt: {}: {e}", tool.to_string_lossy());
            return Some(127);
        }
    };
    let argv: Vec<_> = std::iter::once(real.into_os_string()).chain(args).collect();
    let dir = invoked.parent()?;
    if env::var_os("XT_RUN").is_some() || fs::read_to_string(dir.join(SWITCH)).is_ok_and(|s| s.trim() == "off") {
        return Some(direct(&argv, &path));
    }
    let words: Vec<_> = argv.iter().map(|a| a.to_string_lossy()).collect();
    let words: Vec<_> = words.iter().map(|a| a.as_ref()).collect();
    let custom = !TOOLS.contains(&tool.to_str().unwrap_or(""));
    if !custom && classify::classify(&words).class == Class::Pass {
        return Some(direct(&argv, &path));
    }
    let prepare = || -> Result<_> {
        ensure!(fs::read_to_string(dir.join(SWITCH))?.trim() == "on", "shim switch unavailable");
        let mut cfg = Config::load()?;
        let class = classify::classify_with(&words, &cfg.intercept.tools).class;
        if class == Class::Pass {
            return Ok(None);
        }
        let target = local(&cfg)?.to_owned();
        // Every shell invocation belongs to its own caller, including while queued.
        cfg.defaults.supersede = false;
        let state = State::open()?;
        ensure!(state.root.join("shims").canonicalize()? == dir.canonicalize()?, "shim state directory changed");
        let cwd = env::current_dir()?;
        let gate = crate::gate::connect(&state, &cfg)?;
        let signals = Signals::install()?;
        let (id, owner) = state.reserve_run()?;
        Ok(Some((cfg, state, signals, target, class, cwd, id, owner, gate)))
    };
    let (cfg, state, signals, target, class, cwd, id, _owner, gate) = match prepare() {
        Ok(Some(context)) => context,
        Ok(None) => return Some(direct(&argv, &path)),
        Err(e) => {
            if crate::identity::agent::present() {
                eprintln!("xt: unable to authorise agent ({e})");
                return Some(run::CANNOT_RUN);
            }
            eprintln!("xt: running ungated here ({e})");
            return Some(direct(&argv, &path));
        }
    };
    // From here on every error is final, including a lost supervisor reply.
    let job = run::Intercepted { target, class, cwd, id, argv, path, gate };
    Some(match run::intercepted(&cfg, &state, &signals, job) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("xt: {e:#}");
            run::CANNOT_RUN
        }
    })
}
