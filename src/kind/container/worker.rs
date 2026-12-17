//! One-shot guests on owned native workers. Only the worker supplies the
//! engine. A probe cannot authorise a launch, so check again under the slot.
use super::{Engine, Receipt, engine, files, images};
use crate::{overflow::safe_parent, results::paths};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::Path,
    process::Command,
    time::Instant,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    engine: Engine,
    images: Vec<String>,
}

pub fn valid_image(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(engine::hex)
}

pub(crate) fn read_policy(work: &Path, name: &str) -> Result<String> {
    ensure!(work.is_absolute(), "invalid worker directory");
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(work.join(name))
        .with_context(|| format!("worker requires {name}"))?;
    let m = f.metadata()?;
    // SAFETY: geteuid takes no arguments.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        uid != 0 && m.is_file() && m.uid() == uid && m.mode() & 0o022 == 0 && m.len() <= 65536,
        "invalid worker {name} policy owner or permissions"
    );
    let mut data = String::new();
    f.take(65537).read_to_string(&mut data)?;
    ensure!(data.len() <= 65536, "worker policy too large");
    Ok(data)
}
fn policy(work: &Path) -> Result<Policy> {
    let data = read_policy(work, "container.toml")?;
    let p: Policy = toml::from_str(&data).map_err(|_| anyhow::anyhow!("invalid worker container.toml"))?;
    p.engine.validate()?;
    Ok(p)
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Guest {
    pub(crate) image: String,
    pub(crate) arch: String,
    destination: String,
    offline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<images::Plan>,
}

fn inspect(work: &Path, image: &str, managed: bool, deadline: Option<Instant>) -> Result<(Engine, Guest)> {
    let p = policy(work)?;
    ensure!(
        valid_image(image) && p.images.iter().all(|v| valid_image(v)) && p.images.iter().any(|v| v == image),
        "image not enabled on worker"
    );
    let destination = p.engine.destination(deadline, true)?;
    let (arch, plan) = if managed {
        let source =
            p.engine.sources.iter().find(|s| s.image == image).context("worker has no approved image source")?;
        (source.arch().to_owned(), Some(source.inspect(&p.engine, deadline)?))
    } else {
        (p.engine.check_image(image, None, deadline)?, None)
    };
    Ok((p.engine, Guest { image: image.into(), arch, destination, offline: true, plan }))
}

pub fn probe(work: &Path, image: &str, managed: bool) -> Result<Guest> {
    Ok(inspect(work, image, managed, None)?.1)
}

impl Guest {
    pub(crate) fn cached(&self) -> Option<bool> {
        self.plan.as_ref().map(|p| p.cached)
    }
    pub(crate) fn verify(&self, target: &crate::config::Target) -> Result<()> {
        ensure!(
            target.worker_container()
                && target.image.as_ref() == Some(&self.image)
                && target.arch.as_ref().is_none_or(|a| a == &self.arch)
                && !self.arch.is_empty()
                && self.plan.as_ref().map_or_else(|| target.image_manifest.is_none(), |p| p.verify(target))
                && self.offline
                && engine::hex(&self.destination),
            "wrong worker image, architecture or network"
        );
        Ok(())
    }
}

// This directory is outside the bind mount. Keep its claim across failures
// so even a later *host* command must reconcile the guest first.
pub fn recover(work: &Path, dir: &Path) -> Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    ensure!(fs::symlink_metadata(dir)?.is_dir(), "invalid worker container directory");
    ensure!(fs::read(dir.join("owner"))? == b"xtd-guest-1", "unverified worker container directory");
    if dir.join("remote.json").try_exists()? {
        let mut r = Receipt::read(dir)?;
        if r.attempted && !r.removed {
            r.release(dir, &policy(work)?.engine)?;
        }
    }
    files::discard(dir)
}

pub struct Task<'a> {
    pub work: &'a Path,
    pub dir: &'a Path,
    pub guest: &'a Guest,
    pub run: &'a str,
    pub workspace: &'a str,
    pub source: Option<(&'a Path, &'a str)>,
    pub rel: &'a str,
    pub env: &'a str,
    pub setup: &'a str,
    pub line: &'a str,
    pub deadline: Option<Instant>,
}

impl Task<'_> {
    pub fn execute(
        &self,
        cancelled: impl Fn() -> bool,
        supervise: impl FnOnce(Command) -> Result<i32>,
    ) -> Result<serde_json::Value> {
        let (engine, mut current) = inspect(self.work, &self.guest.image, self.guest.plan.is_some(), self.deadline)?;
        // Another slot may have warmed the cache since the signed probe.
        // Everything except that observation must still match.
        if let (Some(plan), Some(accepted)) = (&mut current.plan, &self.guest.plan) {
            plan.cached = accepted.cached;
        }
        ensure!(current == *self.guest, "worker container settings changed since probe");
        let mut pulled = None;
        let approved = || -> Result<()> {
            let latest = policy(self.work)?;
            ensure!(latest.images.contains(&current.image) && latest.engine == engine, "worker image approval changed");
            Ok(())
        };
        if let Some(plan) = &current.plan {
            let source = images::Source::select(&engine, &current.image, &plan.manifest, Some(&current.arch))?;
            let host = images::Host {
                work: self.work,
                engine: &engine,
                destination: &current.destination,
                deadline: self.deadline,
            };
            pulled = Some(source.prepare(host, approved, &cancelled)?);
        }
        fs::DirBuilder::new().mode(0o700).create(self.dir)?;
        crate::state::write_atomic(&self.dir.join("owner"), b"xtd-guest-1")?;
        let root = self.dir.join("sandbox");
        files::prepare_at(
            &root,
            self.source,
            self.rel,
            self.env,
            (!self.setup.is_empty()).then_some(self.setup),
            self.line,
            self.deadline,
        )?;
        approved()?;
        ensure!(!cancelled(), "container launch cancelled");
        let mut receipt = Receipt::new(
            self.dir,
            current.destination,
            current.arch,
            &current.image,
            true,
            current.plan.as_ref().map(|p| p.policy.clone()),
        )?;
        let id = receipt.create(self.dir, &engine, self.deadline)?;
        let mut cmd = engine.gated();
        cmd.args(["container", "start", "--attach", &id]).process_group(0);
        let code = supervise(cmd)?;
        let exit = engine.exit(&receipt, &id)?;
        ensure!(code == exit, "worker container attachment ended without matching exit");
        receipt.exit = Some(exit);
        receipt.save(self.dir)?;
        receipt.release(self.dir, &engine)?;
        let mut usage = serde_json::json!({
            "workspace":self.workspace,"run":self.run,"exit":exit,"containment":"container",
            "image":current.image,"arch":receipt.arch,"offline":true,"removed":true,
        });
        if let (Some(plan), Some(pulled)) = (&current.plan, pulled) {
            usage["image_manifest"] = plan.manifest.clone().into();
            usage["image_pulled"] = pulled.into();
        }
        let _ = files::measure_into(&root, exit, &mut usage);
        Ok(usage)
    }
}

const LIMIT: u64 = 256 << 20;
pub const MAX_FETCH: u64 = LIMIT + (8 << 20);

// Stage only declared files, while the slot is still held. Never fetch from
// a mutable checkout or an earlier host run at the same slot.
pub fn stage(root: &Path, rel: &str, patterns: &[String], dest: &Path) -> Result<()> {
    let cwd = safe_parent(root, Path::new(rel), false)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dest.parent().context("missing fetch directory")?)?;
    let mut archive = zip::ZipWriter::new(tmp.as_file_mut());
    let mut remaining = LIMIT;
    for name in files::names(&cwd, patterns, None)? {
        let file = paths::open(&cwd, &name)?;
        let size = file.metadata()?.len();
        remaining = remaining.checked_sub(size).context("container outputs exceed 256 MiB")?;
        archive.start_file(
            name,
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        )?;
        ensure!(io::copy(&mut file.take(size + 1), &mut archive)? == size, "container output changed");
    }
    archive.finish()?;
    tmp.persist_noclobber(dest)?;
    Ok(())
}

pub(crate) fn accept(file: fs::File, out: &Path, patterns: &[String]) -> Result<()> {
    ensure!(file.metadata()?.len() <= MAX_FETCH, "container archive too large");
    let mut archive = zip::ZipArchive::new(file)?;
    ensure!(archive.len() <= 2048, "too many worker outputs");
    let mut rules = Vec::new();
    for pattern in patterns {
        let p = pattern.trim_end_matches('/');
        let direct = (!pattern.ends_with('/')).then(|| paths::Pattern::new(p)).transpose()?;
        let nested = paths::literal(p).then(|| paths::Pattern::new(&format!("{p}/**"))).transpose()?;
        rules.push((direct, nested, false));
    }
    let mut staged = std::collections::BTreeMap::new();
    let mut remaining = LIMIT;
    fs::create_dir_all(out)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_owned();
        ensure!(entry.is_file() && !entry.is_symlink() && paths::literal(&name), "unsafe worker output");
        let mut allowed = false;
        for (direct, nested, found) in &mut rules {
            if direct.iter().chain(nested.iter()).any(|rule| rule.matches(&name)) {
                *found = true;
                allowed = true;
            }
        }
        ensure!(allowed, "undeclared worker output");
        let size = entry.size();
        remaining = remaining.checked_sub(size).context("worker outputs exceed 256 MiB")?;
        let parent = safe_parent(out, Path::new(&name).parent().context("missing output parent")?, true)?;
        let dest = out.join(name);
        ensure!(
            fs::symlink_metadata(&dest).is_err() && !staged.contains_key(&dest),
            "refusing to overwrite worker output"
        );
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        ensure!(io::copy(&mut (&mut entry).take(size + 1), &mut tmp)? == size, "incomplete worker output");
        staged.insert(dest, tmp);
    }
    ensure!(rules.iter().all(|v| v.2), "missing worker output");
    for (dest, tmp) in staged {
        tmp.persist_noclobber(dest)?;
    }
    Ok(())
}
