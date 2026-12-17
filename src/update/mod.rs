//! Private managed installs. A single relative symlink commits an immutable pair.
//! The installed worker never restarts itself or deletes an earlier generation.
mod desktop;
mod feed;
mod workers;
use crate::identity;
use anyhow::{Context, Result, ensure};
use feed::{Feed, Release, Signed};
use ring::rand::SecureRandom;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{ErrorKind, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
pub(crate) use workers::{Selected, inspect as inspect_worker, select as ssh_worker};

const MAX_JSON: u64 = 16384;

#[derive(clap::Subcommand)]
pub(crate) enum Action {
    /// Create a private installation. The root must not exist yet
    Install {
        #[arg(long)]
        root: PathBuf,
        /// Absolute directory or HTTPS base URL ending in /
        #[arg(long)]
        source: String,
        /// Independently verified Ed25519 public key (lowercase hex)
        #[arg(long)]
        key: String,
        #[arg(long, default_value = "stable")]
        channel: String,
        /// Install an entire Mac or portable Linux application
        #[arg(long)]
        desktop: bool,
        /// Allow this installation's persistent queue to apply updates
        #[arg(long)]
        auto: bool,
    },
    /// Report this executable's managed installation and stable launcher
    Location,
    #[command(hide = true)]
    DesktopProtocol,
    /// Inspect the local installation without contacting the feed
    Status {
        #[arg(long)]
        root: PathBuf,
    },
    /// Authenticate the offer and remember its sequence without downloading binaries
    Check {
        #[arg(long)]
        root: PathBuf,
    },
    /// Verify and activate an eligible release for subsequent launches
    Apply {
        #[arg(long)]
        root: PathBuf,
        /// Activate only the exact previously reviewed offer from update check
        #[arg(long)]
        expected: Option<String>,
    },
    /// Enable or disable updates from the persistent local queue
    Auto {
        #[arg(long)]
        root: PathBuf,
        #[arg(value_parser=clap::value_parser!(bool),action=clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Print the public key for a 32-byte binary signing seed read from stdin
    PublicKey,
    /// Sign a local feed with a 32-byte binary signing seed read from stdin
    Publish(feed::Publish),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    key: String,
    source: String,
    channel: String,
    auto: bool,
    bucket: u8,
    #[serde(default)]
    desktop: bool,
}

fn digest_name(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn private(dir: &Path) -> Result<()> {
    let m = dir.symlink_metadata()?;
    // SAFETY: geteuid has no arguments.
    ensure!(
        m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0,
        "expected a private installation directory at {}",
        dir.display()
    );
    Ok(())
}

fn regular(path: &Path) -> Result<File> {
    let f = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    ensure!(f.metadata()?.is_file(), "expected a regular file");
    Ok(f)
}

fn json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let f = regular(path)?;
    ensure!(f.metadata()?.len() <= MAX_JSON, "oversize metadata");
    Ok(serde_json::from_reader(f.take(MAX_JSON + 1))?)
}

fn sync(dir: &Path) -> Result<()> {
    Ok(File::open(dir)?.sync_all()?)
}

fn lock(dir: &Path) -> Result<File> {
    let file = File::open(dir)?;
    file.try_lock().context("release directory is busy")?;
    Ok(file)
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let dir = path.parent().context("missing release directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, value)?;
    ensure!(tmp.as_file().metadata()?.len() <= MAX_JSON, "oversize metadata");
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    sync(dir)
}

fn verified(path: &Path, pin: &Pin) -> Result<Release> {
    let signed: Signed = json(path)?;
    signed.verify(&pin.key, &pin.channel)?;
    signed.release.check_kind(pin)?;
    Ok(signed.release)
}

fn current(root: &Path, pin: &Pin) -> Result<Option<Release>> {
    let target = match fs::read_link(root.join("current")) {
        Ok(target) => target,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("invalid current release link"),
    };
    let id = target
        .to_str()
        .and_then(|s| s.strip_prefix("releases/"))
        .filter(|s| digest_name(s))
        .context("unexpected current release path")?;
    let dir = root.join(&target);
    private(&dir)?;
    let release = verified(&dir.join("release.json"), pin)?;
    ensure!(release.id()? == id, "wrong installed release");
    Ok(Some(release))
}

fn check_release(dir: &Path, r: &Release) -> Result<()> {
    r.check_desktop(dir)?;
    let bin = r.bin(dir);
    for (name, object) in [("xt", &r.xt), ("xtd", &r.xtd)] {
        let path = bin.join(name);
        let m = regular(&path)?.metadata()?;
        ensure!(
            m.len() == object.length
                && m.nlink() == 1
                && m.mode() & 0o7777 == 0o500
                && crate::helper_version(&path)? == object.sha256,
            "{name} release digest or permissions mismatch"
        );
    }
    workers::check(&bin, r)
}

// Check all digests before starting either program. Don't inherit agent keys,
// provider credentials, the caller's working tree or a live state directory.
fn smoke(dir: &Path, r: &Release) -> Result<()> {
    check_release(dir, r)?;
    let home = tempfile::tempdir()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let probe = |name: &str, args: &[&str], want: &str| -> Result<()> {
        let out = crate::proc::output_limited(
            Command::new(r.bin(dir).join(name))
                .args(args)
                .env_clear()
                .current_dir(home.path())
                .env("HOME", home.path())
                .env("XT_STATE_DIR", home.path().join("state"))
                .env("XT_CONFIG", home.path().join("empty.toml")),
            None,
            Some(deadline),
            true,
            4096,
        )?;
        ensure!(
            out.status.success() && out.stdout == format!("{want}\n").as_bytes(),
            "{name} failed release self-check"
        );
        Ok(())
    };
    for name in ["xt", "xtd"] {
        probe(name, &["--version"], &format!("{name} {}", r.version))?;
    }
    if r.desktop.is_some() {
        probe("xt-tray", &["--version"], &format!("xt-tray {}", r.version))?;
        // A client predating this layout cannot validate the next release
        // or keep the tray shortcut on the stable launcher after activation.
        probe("xt", &["update", "desktop-protocol"], "1")?;
    }
    probe("xtd", &[crate::WORKER_PROTOCOL, "version", "."], &r.xtd.sha256)?;
    check_release(dir, r)
}

fn activate(root: &Path, feed: &Feed, offer: &Signed) -> Result<()> {
    let r = &offer.release;
    let releases = root.join("releases");
    let relative = Path::new("releases").join(r.id()?);
    let dir = root.join(&relative);
    // An interruption after rename but before commit leaves a reusable pair.
    if dir.try_exists()? {
        private(&dir)?;
        let saved: Signed = json(&dir.join("release.json"))?;
        ensure!(serde_json::to_vec(&saved)? == serde_json::to_vec(offer)?, "conflicting staged release");
        smoke(&dir, r)?;
    } else {
        let stage = tempfile::Builder::new().permissions(fs::Permissions::from_mode(0o700)).tempdir_in(&releases)?;
        r.download(feed, stage.path())?;
        write_json(&stage.path().join("release.json"), offer)?;
        smoke(stage.path(), r)?;
        fs::rename(stage.path(), &dir)?;
        sync(&releases)?;
    }
    let tmp = tempfile::tempdir_in(root)?;
    symlink(relative, tmp.path().join("next"))?;
    r.fresh()?;
    crate::proc::check(None)?;
    fs::rename(tmp.path().join("next"), root.join("current"))?;
    sync(root)
}

enum Mode {
    Install,
    Status,
    Check,
    Apply(Option<String>),
    Automatic,
    Toggle(bool),
}

fn manage(root: &Path, mode: Mode) -> Result<serde_json::Value> {
    private(root)?;
    let root = root.canonicalize()?;
    let _lock = lock(&root)?;
    private(&root.join("releases"))?;
    let settings = root.join("install.json");
    let mut pin: Pin = json(&settings)?;
    if matches!(mode, Mode::Automatic) && !pin.auto {
        return Ok(serde_json::Value::Null);
    }
    if let Mode::Toggle(enabled) = mode {
        pin.auto = enabled;
        write_json(&settings, &pin)?;
    }
    let mut active = current(&root, &pin)?;
    let last = root.join("seen.json");
    let mut seen: Signed = json(&last)?;
    seen.verify(&pin.key, &pin.channel)?;
    seen.release.check_kind(&pin)?;
    let mut outcome = "status";
    if matches!(mode, Mode::Check | Mode::Apply(_) | Mode::Automatic | Mode::Install) {
        let feed = Feed::open(&pin.source)?;
        let check_only = matches!(mode, Mode::Check);
        if !matches!(mode, Mode::Install) {
            let offer = feed.latest(&pin)?;
            let r = &offer.release;
            if let Mode::Apply(Some(expected)) = &mode {
                ensure!(
                    seen.release.id()? == *expected && r.id()? == *expected,
                    "update offer changed, check again before installing"
                );
            }
            for prior in active.iter().chain([&seen.release]) {
                prior.check_successor(r)?;
                ensure!(
                    r.sequence > prior.sequence || (r.sequence == prior.sequence && r.id()? == prior.id()?),
                    "release rollback or conflicting sequence"
                );
            }
            // Commit the high-water mark before rollout or any object request.
            if r.sequence > seen.release.sequence {
                write_json(&last, &offer)?;
                seen = offer;
            }
        }
        let r = &seen.release;
        r.fresh()?;
        if let Some(prior) = &active {
            workers::coverage(prior, r)?;
        }
        outcome = if active.as_ref().is_some_and(|a| a.sequence == r.sequence) {
            check_release(&root.join("releases").join(r.id()?), r)?;
            "current"
        } else if pin.bucket >= r.rollout {
            "deferred"
        } else if check_only {
            "available"
        } else {
            activate(&root, &feed, &seen)?;
            active = Some(current(&root, &pin)?.context("missing current release")?);
            "activated"
        };
    }
    Ok(
        serde_json::json!({"outcome":outcome, "offer_id":seen.release.id()?,"channel":pin.channel,"auto":pin.auto,"key":pin.key,
        "desktop":pin.desktop,"bin":active.as_ref().map(|r|r.bin(&root.join("current"))), "active":active,"seen":seen.release,"bucket":pin.bucket,"root":root}),
    )
}

pub(crate) fn run(action: Action) -> Result<i32> {
    let report = match action {
        Action::DesktopProtocol => {
            println!("1");
            return Ok(0);
        }
        Action::PublicKey => {
            println!("{}", feed::public_key()?);
            return Ok(0);
        }
        Action::Publish(p) => {
            p.run()?;
            return Ok(0);
        }
        Action::Install { root, source, key, channel, auto, desktop } => {
            identity::verifying_key(&key)?;
            let mut bytes = [0; 4];
            ring::rand::SystemRandom::new()
                .fill(&mut bytes)
                .map_err(|_| anyhow::anyhow!("rollout randomness unavailable"))?;
            let pin = Pin { key, source, channel, auto, desktop, bucket: (u32::from_le_bytes(bytes) % 100) as u8 };
            let offer = Feed::open(&pin.source)?.latest(&pin)?;
            let create = |dir: &Path| fs::DirBuilder::new().mode(0o700).create(dir);
            create(&root).context("installation needs a new directory")?;
            create(&root.join("releases"))?;
            write_json(&root.join("seen.json"), &offer)?;
            write_json(&root.join("install.json"), &pin)?;
            sync(root.canonicalize()?.parent().context("invalid installation root")?)?;
            manage(&root, Mode::Install)?
        }
        Action::Status { root } => manage(&root, Mode::Status)?,
        Action::Check { root } => manage(&root, Mode::Check)?,
        Action::Apply { root, expected } => manage(&root, Mode::Apply(expected))?,
        Action::Location => {
            let exe = std::env::current_exe()?.canonicalize()?;
            let (root, release) = installation(&exe)?.context("not a managed installation")?;
            serde_json::json!({"root":root,"bin":release.bin(&root.join("current")),
                "desktop":release.desktop.is_some(),"sequence":release.sequence,"version":release.version})
        }
        Action::Auto { root, enabled } => manage(&root, Mode::Toggle(enabled))?,
    };
    println!("{report}");
    Ok(0)
}

// Only persistent references follow "current". For a particular job, helpers
// continue to be resolved relative to the actual executable that started it.
fn installation(exe: &Path) -> Result<Option<(PathBuf, Release)>> {
    let Some(bin) = exe.parent() else { return Ok(None) };
    let dir = desktop::generation(bin);
    let Some(parent) = dir.parent() else { return Ok(None) };
    if !parent.ends_with("releases") || !dir.file_name().and_then(|s| s.to_str()).is_some_and(digest_name) {
        return Ok(None);
    }
    let root = parent.parent().context("missing installation root")?;
    if !root.join("install.json").try_exists()? {
        return Ok(None);
    }
    private(root)?;
    private(parent)?;
    private(dir)?;
    let pin: Pin = json(&root.join("install.json"))?;
    let r = verified(&dir.join("release.json"), &pin)?;
    ensure!(r.bin(dir) == bin, "unexpected managed executable directory");
    ensure!(dir.ends_with(r.id()?) && current(root, &pin)?.is_some(), "invalid managed installation");
    Ok(Some((root.to_owned(), r)))
}

pub(crate) fn launcher(exe: PathBuf) -> Result<PathBuf> {
    match installation(&exe)? {
        Some((root, release)) => {
            Ok(release.bin(&root.join("current")).join(exe.file_name().context("missing executable")?))
        }
        None => Ok(exe),
    }
}

pub(crate) fn schedule() {
    let Ok(Some((root, _))) = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(anyhow::Error::from)
        .and_then(|p| installation(&p))
    else {
        return;
    };
    // Never block admission, including on update failure. Opt-in is checked
    // under the directory lock on every pass.
    if let Err(e) = std::thread::Builder::new().name("release-check".into()).spawn(move || {
        loop {
            if let Err(e) = manage(&root, Mode::Automatic) {
                eprintln!("xtd: signed update: {e:#}");
            }
            std::thread::sleep(Duration::from_secs(6 * 3600));
        }
    }) {
        eprintln!("xtd: cannot start update checks: {e}");
    }
}
