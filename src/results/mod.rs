//! Result collection is part of an explicit run. The execution site sends
//! a bounded manifest and only the bytes named by artifact declarations.
mod junit;
pub(crate) mod paths;
mod receive;
mod store;
pub(crate) use store::Store;

use crate::{
    config::{Target, valid_name},
    kind::Job,
};
use anyhow::{Context, Result, ensure};
use clap::Args;
use paths::Pattern;
pub use receive::{accept, artifact, finish, merge, results, transport_error};
use ring::digest;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Seek, Write},
    path::Path,
};

const MAX_FILES: usize = 128;
const MAX_BYTES: u64 = 128 << 20;
const MAX_XML: u64 = 32 << 20;
const MAX_REPORT: u64 = 4 << 20;
pub const MAX_ARCHIVE: u64 = MAX_BYTES + MAX_REPORT + (1 << 20);

#[derive(Default, Clone, Args, Serialize)]
pub struct Options {
    /// Collect JUnit summaries without copying XML. Repeat for more reports
    #[arg(long, value_name = "GLOB")]
    junit: Vec<String>,
    /// Return this group of files with sizes and SHA-256 digests
    #[arg(long = "artifact", value_name = "NAME=GLOB")]
    artifact: Vec<String>,
    /// Return 1 when the command succeeded but JUnit reports failures or errors
    #[arg(long)]
    pub fail_on_test_failures: bool,
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    junit: Vec<String>,
    defaults: Vec<String>,
    artifacts: Vec<Requested>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upload: Option<store::Upload>,
    fail_on_test_failures: bool,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Requested {
    name: String,
    pattern: String,
}

pub fn validate_defaults(patterns: &[String]) -> Result<()> {
    ensure!(patterns.len() <= 64, "too many JUnit patterns");
    for pattern in patterns {
        Pattern::new(pattern)?;
    }
    Ok(())
}

impl Options {
    pub fn expand(&mut self, expand: impl Fn(&str) -> String) {
        for s in self.junit.iter_mut().chain(&mut self.artifact) {
            *s = expand(s);
        }
    }
    pub fn spec(&self, target: Option<&Target>) -> Result<Spec> {
        let mut artifacts = Vec::new();
        for binding in &self.artifact {
            let (name, pattern) = binding.split_once('=').context("--artifact expects NAME=GLOB")?;
            artifacts.push(Requested { name: name.into(), pattern: pattern.into() });
        }
        let spec = Spec {
            junit: self.junit.clone(),
            defaults: target.map(|t| t.results.clone()).unwrap_or_default(),
            fail_on_test_failures: self.fail_on_test_failures,
            artifacts,
            upload: None,
        };
        spec.validate()?;
        Ok(spec)
    }
    pub fn needs_reports(&self, t: &Target) -> bool {
        self.fail_on_test_failures && self.junit.is_empty() && t.results.is_empty()
    }
}

fn valid_name_for_artifact(name: &str) -> bool {
    valid_name(name) && !name.starts_with(['.', '-']) && name.len() <= 64
}

impl Spec {
    pub(crate) fn prepare(&mut self, cfg: &crate::config::Config, target: &Target, id: &str) -> Result<()> {
        if self.has_artifacts()
            && let Some(name) = &target.artifact_store
        {
            self.upload = Some(cfg.artifact_stores[name].authorize(name, id)?);
        }
        Ok(())
    }
    pub fn validate_worker(&self, work: &Path, id: &str) -> Result<()> {
        self.validate()?;
        if let Some(upload) = &self.upload {
            upload.permitted(work, id)?;
        }
        Ok(())
    }
    pub(crate) fn offline(&self) -> Result<()> {
        ensure!(self.upload.is_none(), "offline jobs cannot receive artifact upload credentials");
        self.validate()
    }
    pub fn has_artifacts(&self) -> bool {
        !self.artifacts.is_empty()
    }
    pub(crate) fn requested_paths(&self) -> Result<Vec<Pattern>> {
        self.junit
            .iter()
            .chain(&self.defaults)
            .chain(self.artifacts.iter().map(|a| &a.pattern))
            .map(|s| Pattern::new(s))
            .collect()
    }
    pub fn enabled(&self) -> bool {
        !self.junit.is_empty() || !self.defaults.is_empty() || !self.artifacts.is_empty()
    }
    pub fn validate(&self) -> Result<()> {
        if let Some(upload) = &self.upload {
            ensure!(self.has_artifacts(), "unexpected artifact store");
            upload.validate()?;
        }
        validate_defaults(&self.junit)?;
        validate_defaults(&self.defaults)?;
        ensure!(self.artifacts.len() <= 64, "too many artifact patterns");
        for a in &self.artifacts {
            ensure!(valid_name_for_artifact(&a.name), "invalid artifact name {:?}", a.name);
            Pattern::new(&a.pattern)?;
        }
        Ok(())
    }
    pub fn json(&self) -> Result<String> {
        if self.enabled() { Ok(serde_json::to_string(self)?) } else { Ok(String::new()) }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub version: u8,
    pub run: String,
    pub command_exit: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shards: Vec<crate::shard::Outcome>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted: usize,
    pub summary: Option<junit::Summary>,
    pub artifacts: Vec<Artifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    object: Option<store::Object>,
    #[serde(default)]
    pub errors: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}
impl Report {
    fn new(run: &str, code: i32) -> Self {
        Self {
            version: 1,
            run: run.into(),
            omitted: 0,
            shards: vec![],
            command_exit: code,
            summary: None,
            artifacts: vec![],
            object: None,
            errors: vec![],
        }
    }
}

fn hash_copy(mut src: impl Read, mut dest: impl Write, expected: u64) -> Result<String> {
    ensure!(expected <= store::MAX_OBJECT, "artifact too large");
    let mut ctx = digest::Context::new(&digest::SHA256);
    let mut buffer = [0; 65536];
    let mut copied = 0;
    loop {
        let n = src.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        copied += n as u64;
        ensure!(copied <= expected, "artifact grew during collection");
        ctx.update(&buffer[..n]);
        dest.write_all(&buffer[..n])?;
    }
    ensure!(copied == expected, "incomplete artifact");
    Ok(ctx.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

fn read_junit(root: &Path, spec: &Spec) -> Result<Option<junit::Summary>> {
    if spec.junit.is_empty() && spec.defaults.is_empty() {
        return Ok(None);
    }
    let mut files = BTreeSet::new();
    for (pattern, required) in spec.junit.iter().map(|p| (p, true)).chain(spec.defaults.iter().map(|p| (p, false))) {
        let found = Pattern::new(pattern)?.find(root)?;
        ensure!(!required || !found.is_empty(), "no JUnit files match {pattern:?}");
        files.extend(found);
        ensure!(files.len() <= MAX_FILES, "too many JUnit files");
    }
    if files.is_empty() {
        ensure!(!spec.fail_on_test_failures, "no JUnit reports for --fail-on-test-failures");
        return Ok(None);
    }
    let mut summary = junit::Summary::default();
    let mut remaining = MAX_XML;
    for path in files {
        let file = paths::open(root, &path)?;
        let mut bytes = Vec::new();
        file.take(remaining + 1).read_to_end(&mut bytes)?;
        remaining = remaining.checked_sub(bytes.len() as u64).context("JUnit reports exceed 32 MiB")?;
        summary.parse(&bytes).with_context(|| format!("invalid JUnit report {path:?}"))?;
        ensure!(serde_json::to_vec(&summary)?.len() <= MAX_REPORT as usize, "JUnit summary too large");
    }
    Ok(Some(summary))
}

fn plan(root: &Path, spec: &Spec) -> Result<Inputs> {
    let mut inputs = Vec::new();
    let mut seen = BTreeSet::new();
    let mut bytes = 0u64;
    for a in &spec.artifacts {
        let found = Pattern::new(&a.pattern)?.find(root)?;
        ensure!(!found.is_empty(), "no files match artifact {}={:?}", a.name, a.pattern);
        for path in found {
            if !seen.insert((a.name.clone(), path.clone())) {
                continue;
            }
            ensure!(seen.len() <= MAX_FILES, "too many artifacts (limit {MAX_FILES})");
            let file = paths::open(root, &path)?;
            let length = file.metadata()?.len();
            bytes = bytes.checked_add(length).context("artifact byte count overflow")?;
            if spec.upload.is_some() {
                ensure!(bytes <= store::MAX_FILES_BYTES, "artifacts exceed 1 GiB");
            } else {
                ensure!(bytes <= MAX_BYTES, "artifacts exceed 128 MiB");
            }
            inputs.push((a.name.clone(), path, file, length));
        }
    }
    Ok(inputs)
}

pub fn stage_remote(root: &Path, rel: &str, dir: &Path, spec: &Spec, id: &str, code: i32) -> Result<()> {
    let cwd = crate::overflow::safe_parent(root, Path::new(rel), false)?;
    let file = tempfile::NamedTempFile::new_in(dir)?;
    let archive = pack(file, &cwd, spec, id, code)?;
    archive.persist_noclobber(dir.join(format!("results-{id}.zip")))?;
    Ok(())
}

type Inputs = Vec<(String, String, File, u64)>;

fn pack_files<W: Write + Seek>(archive: &mut zip::ZipWriter<W>, files: Inputs) -> Result<Vec<Artifact>> {
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o600);
    let mut artifacts = Vec::new();
    for (name, path, file, bytes) in files {
        archive.start_file(format!("artifacts/{name}/{path}"), options)?;
        let sha256 = hash_copy(file, archive.by_ref(), bytes)?;
        artifacts.push(Artifact { name, path, bytes, sha256 });
    }
    Ok(artifacts)
}

fn collect<W: Write + Seek>(
    archive: &mut zip::ZipWriter<W>,
    root: &Path,
    spec: &Spec,
    report: &mut Report,
) -> Result<()> {
    let files = plan(root, spec)?;
    if let Some(upload) = &spec.upload
        && upload.required(files.iter().map(|f| f.3).sum())
    {
        let mut object = zip::ZipWriter::new(tempfile::tempfile()?);
        let artifacts = pack_files(&mut object, files)?;
        report.object = Some(upload.put(object.finish()?)?);
        report.artifacts = artifacts;
    } else {
        report.artifacts = pack_files(archive, files)?;
    }
    Ok(())
}

pub fn pack<W: Write + Seek>(dest: W, root: &Path, spec: &Spec, id: &str, code: i32) -> Result<W> {
    spec.validate()?;
    let mut report = Report::new(id, code);
    match read_junit(root, spec) {
        Ok(summary) => report.summary = summary,
        Err(e) => report.errors.push(format!("{e:#}")),
    }
    let mut archive = zip::ZipWriter::new(dest);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o600);
    if let Err(e) = collect(&mut archive, root, spec, &mut report) {
        report.errors.push(format!("{e:#}"));
    }
    let manifest = serde_json::to_vec(&report)?;
    ensure!(manifest.len() <= MAX_REPORT as usize, "result manifest too large");
    archive.start_file("report.json", options)?;
    archive.write_all(&manifest)?;
    Ok(archive.finish()?)
}

pub fn local(job: &Job, code: i32) -> Result<()> {
    let file = pack(tempfile::tempfile()?, job.cwd, &job.results, job.id, code)?;
    accept(job, code, file)
}
