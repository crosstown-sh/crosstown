//! Transfer files out of band from bounded JSON messages. The adapter
//! sees only the parentless snapshot, never a repo or an origin URL.
use super::Receipt;
use crate::{
    kind::Job,
    proc,
    results::{
        self,
        paths::{self, Pattern},
    },
    state::State,
    time,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Command,
};

const MAX_BUNDLE: u64 = 256 << 20;
const MAX_ENTRIES: usize = 2048;

pub(super) fn validate_fetch(patterns: &[String]) -> Result<()> {
    ensure!(patterns.len() <= 128, "too many executor fetch patterns");
    for pattern in patterns {
        Pattern::new(pattern)?;
    }
    Ok(())
}

fn directory(state: &State, id: &str) -> PathBuf {
    state.run_dir(id).join("executor-transfer")
}

pub(crate) fn discard(state: &State, id: &str) -> Result<()> {
    let path = directory(state, id);
    if path.try_exists()? {
        ensure!(fs::symlink_metadata(&path)?.is_dir(), "invalid executor staging directory");
        fs::remove_dir_all(&path)?;
    }
    Ok(())
}

pub(super) struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("xt: could not clear executor staging: {e}");
        }
    }
}

impl Staging {
    pub(super) fn new(job: &Job) -> Result<Self> {
        let path = directory(job.state, job.id);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path.canonicalize()?))
    }

    pub(super) fn package(&self, job: &Job) -> Result<Value> {
        let root = job.repo.context("executor needs a repository")?.object_root();
        let commit = &job.snapshot.context("missing executor snapshot")?.commit;
        ensure!(job.env.secrets.is_empty(), "executor cannot receive keychain secrets");
        let dir = self.0.join("payload");
        fs::create_dir(&dir)?;
        let mut cmd = Command::new("git");
        cmd.current_dir(root)
            .args(["--no-replace-objects", "pack-objects", "--quiet", "--revs", "--threads=1"])
            .arg(dir.join("source"));
        for key in &job.target.job_provider.as_ref().context("missing adapter")?.env {
            cmd.env_remove(key);
        }
        let out = proc::output_limited(&mut cmd, Some(format!("{commit}\n").as_bytes()), job.deadline, true, 65536)?;
        ensure!(out.status.success(), "cannot package executor snapshot");
        let hash = std::str::from_utf8(&out.stdout)?.trim();
        ensure!(matches!(hash.len(), 40 | 64) && hash.bytes().all(|b| b.is_ascii_hexdigit()), "invalid Git pack hash");
        let pack = dir.join(format!("source-{hash}.pack"));
        ensure!(pack.is_file(), "missing snapshot pack");
        proc::check(job.deadline)?;
        let remaining =
            job.deadline.context("missing executor deadline")?.saturating_duration_since(std::time::Instant::now());
        Ok(json!({"pack":pack,"commit":commit,"directory":job.rel,"command":job.line,"setup":job.target.setup,
            "environment":job.env.script(),"fetch":job.fetch,"results":job.results,
            "deadline_ms": time::now_us()/1000 + remaining.as_millis() as u64}))
    }

    pub(super) fn discard_payload(&self) -> Result<()> {
        Ok(fs::remove_dir_all(self.0.join("payload"))?)
    }

    pub(super) fn archive(&self) -> PathBuf {
        self.0.join("output.zip")
    }

    pub(super) fn collect(&self, job: &Job, receipt: &Receipt) -> Result<()> {
        let mut file = paths::open(&self.0, "output.zip")?;
        ensure!(file.metadata()?.len() <= MAX_BUNDLE, "output archive too large");
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buf = [0; 65536];
        loop {
            proc::check(job.deadline)?;
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        ensure!(crate::identity::hex(hash.finish().as_ref()) == receipt.sha256, "executor output digest mismatch");
        file.rewind()?;
        let mut zip = zip::ZipArchive::new(file)?;
        ensure!(zip.len() <= MAX_ENTRIES, "too many executor outputs");
        let stage = self.0.join("verified");
        fs::create_dir(&stage)?;
        let files = stage.join("files");
        fs::create_dir(&files)?;
        let fetch = job.fetch.iter().map(|p| Pattern::new(p)).collect::<Result<Vec<_>>>()?;
        let reports = job.results.requested_paths()?;
        let mut publish = BTreeSet::new();
        let mut remaining = MAX_BUNDLE;
        for index in 0..zip.len() {
            proc::check(job.deadline)?;
            let entry = zip.by_index(index)?;
            ensure!(entry.is_file() && !entry.is_symlink(), "unsafe executor output");
            let name = std::str::from_utf8(entry.name_raw())?;
            ensure!(paths::literal(name), "unsafe executor output path");
            if !matches!(name, "stdout" | "stderr") {
                let path = name.strip_prefix("files/").context("unexpected executor output")?;
                if fetch.iter().any(|p| p.matches(path))
                    || job.fetch.iter().any(|dir| {
                        paths::literal(dir) && path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
                    })
                {
                    publish.insert(path.to_owned());
                } else {
                    ensure!(reports.iter().any(|p| p.matches(path)), "undeclared executor output");
                }
            }
            let size = entry.size();
            remaining = remaining.checked_sub(size).context("executor output exceeds limit")?;
            let dest = stage.join(name);
            fs::create_dir_all(dest.parent().context("missing output directory")?)?;
            let mut out = File::create_new(dest)?;
            let n = io::copy(&mut entry.take(size + 1), &mut out)?;
            ensure!(n == size, "wrong executor output length");
        }
        let stdout = paths::open(&stage, "stdout")?;
        let stderr = paths::open(&stage, "stderr")?;
        emit(job, stdout, io::stdout().lock())?;
        emit(job, stderr, io::stderr().lock())?;
        if job.results.enabled() {
            let archive = results::pack(tempfile::tempfile()?, &files, &job.results, job.id, receipt.exit)?;
            results::accept(job, receipt.exit, archive)?;
        }
        if !publish.is_empty() {
            let root = job.fetch_dir();
            fs::create_dir_all(&root)?;
            for path in publish {
                proc::check(job.deadline)?;
                let rel = Path::new(&path);
                let dir = crate::overflow::safe_parent(&root, rel.parent().context("no output parent")?, true)?;
                let mut staged = tempfile::NamedTempFile::new_in(&dir)?;
                io::copy(&mut paths::open(&files, &path)?, staged.as_file_mut())?;
                staged.persist_noclobber(root.join(rel)).context("refusing to overwrite a fetched file")?;
            }
        }
        Ok(())
    }
}

fn emit(job: &Job, mut file: File, mut to: impl Write) -> Result<()> {
    let mut buf = [0; 16384];
    loop {
        proc::check(job.deadline)?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        let _ = to.write_all(&buf[..n]);
        if let Ok(mut log) = job.log.lock() {
            let _ = log.write_all(&buf[..n]);
        }
    }
}
