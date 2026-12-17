//! Receive into private staging files. Check the whole manifest, names,
//! byte budget and digests before publishing the artifact directory.
use super::*;
use crate::{
    identity::agent,
    kind::Outcome,
    run::CANNOT_RUN,
    state::{self, State},
};
use std::{fs, io::SeekFrom, path::PathBuf};

#[derive(Serialize, Deserialize)]
pub struct Stored {
    pub report: Report,
    pub artifact_root: Option<PathBuf>,
}

fn load(state: &State, id: &str) -> Result<Stored> {
    let bytes = fs::read(state.run_dir(id).join("results.json")).context("no results for this run")?;
    let stored: Stored = serde_json::from_slice(&bytes)?;
    ensure!(stored.report.run == id && stored.report.version == 1, "wrong results record");
    Ok(stored)
}

fn save(job: &Job, report: Report, artifact_root: Option<PathBuf>) -> Result<()> {
    let data = serde_json::to_vec(&Stored { report, artifact_root })?;
    state::write_atomic(&job.state.run_dir(job.id).join("results.json"), &data)?;
    Ok(())
}

fn validate(report: &Report, spec: &Spec, id: &str, code: i32) -> Result<()> {
    ensure!(
        report.run == id && report.command_exit == code && report.version == 1 && report.shards.is_empty(),
        "incorrect result identity or exit"
    );
    ensure!(report.omitted == 0 && report.errors.len() <= 64, "too many collection errors");
    if let Some(s) = &report.summary {
        s.validate()?;
    } else {
        ensure!(
            !report.errors.is_empty() || (spec.junit.is_empty() && !spec.fail_on_test_failures),
            "missing JUnit summary"
        );
    }
    ensure!(report.artifacts.len() <= MAX_FILES, "too many returned artifacts");
    let rules = spec.artifacts.iter().map(|a| Pattern::new(&a.pattern)).collect::<Result<Vec<_>>>()?;
    let mut found = vec![false; rules.len()];
    let limit = if report.object.is_some() { store::MAX_FILES_BYTES } else { MAX_BYTES };
    let mut remaining = limit;
    let mut seen = BTreeSet::new();
    for a in &report.artifacts {
        ensure!(
            valid_name_for_artifact(&a.name) && paths::literal(&a.path) && seen.insert((&a.name, &a.path)),
            "unsafe or duplicate artifact"
        );
        remaining = remaining.checked_sub(a.bytes).context("artifacts exceed byte limit")?;
        let mut allowed = false;
        for (i, rule) in rules.iter().enumerate() {
            if spec.artifacts[i].name == a.name && rule.matches(&a.path) {
                found[i] = true;
                allowed = true;
            }
        }
        ensure!(allowed, "undeclared artifact");
    }
    let total = limit - remaining;
    if let Some(object) = &report.object {
        ensure!(!report.artifacts.is_empty(), "empty artifact object");
        object.check(spec.upload.as_ref().context("unsolicited artifact object")?, total)?;
    }
    if !report.artifacts.is_empty() {
        ensure!(
            spec.upload.as_ref().is_some_and(|u| u.required(total)) == report.object.is_some(),
            "wrong artifact delivery for this size"
        );
    }
    ensure!(!report.errors.is_empty() || found.into_iter().all(|ok| ok), "missing requested artifacts");
    Ok(())
}

fn write_one(src: impl Read, entry: &Artifact, dest: &Path) -> Result<()> {
    ensure!(paths::literal(&entry.path), "unsafe artifact");
    let target = dest.join(&entry.path);
    fs::create_dir_all(target.parent().context("no parent")?)?;
    let file = File::create_new(&target)?;
    ensure!(hash_copy(src, file, entry.bytes)? == entry.sha256, "artifact digest mismatch for {:?}", entry.path);
    Ok(())
}

fn publish(dir: tempfile::TempDir, dest: &Path) -> Result<PathBuf> {
    ensure!(!dest.try_exists()?, "artifact destination already exists: {}", dest.display());
    fs::rename(dir.path(), dest)?;
    Ok(dest.canonicalize()?)
}

pub fn accept(job: &Job, code: i32, mut source: impl Read + Seek) -> Result<()> {
    ensure!(source.seek(SeekFrom::End(0))? <= MAX_ARCHIVE, "oversized result archive");
    let mut archive = zip::ZipArchive::new(source)?;
    ensure!(archive.len() <= MAX_FILES + 1, "too many result entries");
    let mut manifest = vec![];
    {
        let entry = archive.by_name("report.json")?;
        ensure!(entry.is_file() && !entry.is_symlink() && entry.size() <= MAX_REPORT, "invalid report file");
        entry.take(MAX_REPORT + 1).read_to_end(&mut manifest)?;
        ensure!(manifest.len() <= MAX_REPORT as usize, "result manifest too large");
    }
    let report: Report = serde_json::from_slice(&manifest)?;
    validate(&report, &job.results, job.id, code)?;
    if report.object.is_some() {
        ensure!(archive.len() == 1, "unexpected inline files with artifact object");
        return save(job, report, None);
    }
    ensure!(report.artifacts.len() + 1 == archive.len(), "unexpected result entries");
    let mut root = None;
    if !report.artifacts.is_empty() {
        fs::create_dir_all(job.out)?;
        ensure!(fs::symlink_metadata(job.out)?.is_dir(), "unsafe output directory");
        let staging = tempfile::tempdir_in(job.out)?;
        for a in &report.artifacts {
            let entry = archive.by_name(&format!("artifacts/{}/{}", a.name, a.path))?;
            ensure!(entry.is_file() && !entry.is_symlink() && entry.size() == a.bytes, "invalid artifact entry");
            write_one(entry, a, &staging.path().join(&a.name))?;
        }
        root = Some(publish(staging, &job.out.join("artifacts"))?);
    }
    save(job, report, root)
}

pub fn transport_error(job: &Job, code: i32, e: anyhow::Error) {
    let mut report = Report::new(job.id, code);
    report.errors.push(format!("could not collect results: {e:#}"));
    if let Err(e) = save(job, report, None) {
        eprintln!("xt: could not save result error: {e:#}");
    }
}

pub fn finish(job: &Job, outcome: Outcome) -> Outcome {
    let Outcome::Exited(code) = outcome else { return outcome };
    if !job.results.enabled() {
        return outcome;
    }
    let results = match load(job.state, job.id) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("xt: {e:#}");
            return Outcome::Exited(if code == 0 { CANNOT_RUN } else { code });
        }
    };
    let r = results.report;
    let mut exit = code;
    if let Some(summary) = r.summary {
        if !job.quiet {
            print_summary(&summary, false);
        }
        if code == 0 && job.results.fail_on_test_failures && summary.failures + summary.errors > 0 {
            exit = 1;
        }
    }
    if let Some(object) = r.object
        && !job.quiet
    {
        eprintln!("xt: {} artifact files in {} (xt artifact {} NAME)", r.artifacts.len(), object.location, job.id);
    }
    if let Some(root) = results.artifact_root
        && !job.quiet
    {
        eprintln!("xt: {} artifact files in {}", r.artifacts.len(), root.display());
    }
    if !r.errors.is_empty() && code == 0 {
        exit = CANNOT_RUN;
    }
    for err in r.errors {
        eprintln!("xt: {}", err.escape_debug());
    }
    Outcome::Exited(exit)
}

/// Only local group owners create shard links. A provider cannot name
/// other runs in a result manifest.
pub fn merge(state: &State, id: &str, code: i32, parts: Vec<crate::shard::Outcome>, quiet: bool) -> Result<()> {
    let mut report = Report::new(id, code);
    let mut remaining = MAX_REPORT as usize / 2;
    let mut omitted = 0;
    for part in &parts {
        let index = part.index;
        let Some(child) = part.run.as_ref() else {
            report.errors.push(format!("shard {index} did not start"));
            continue;
        };
        if !state.run_dir(child).join("results.json").try_exists()? {
            if state.read_meta(child)?.state != crate::state::RunState::Done {
                report.errors.push(format!("shard {index} did not complete"));
            }
            continue;
        }
        let src = load(state, child)?.report;
        if !src.errors.is_empty() {
            report.errors.push(format!("shard {index} had collection errors, see xt results {child}"));
        }
        if let Some(s) = src.summary {
            s.validate()?;
            let dest = report.summary.get_or_insert_default();
            dest.tests += s.tests;
            dest.failures += s.failures;
            dest.errors += s.errors;
            dest.skipped += s.skipped;
            for mut f in s.failed {
                f.suite = format!("[shard {index}] {}", f.suite);
                let len = serde_json::to_vec(&f)?.len() + 1;
                if len <= remaining {
                    dest.failed.push(f);
                    remaining -= len;
                } else {
                    omitted += 1;
                }
            }
        }
    }
    if !quiet && let Some(s) = &report.summary {
        print_summary(s, false);
    }
    report.shards = parts;
    report.omitted = omitted;
    let data = serde_json::to_vec(&Stored { report, artifact_root: None })?;
    state::write_atomic(&state.run_dir(id).join("results.json"), &data)?;
    Ok(())
}

fn print_summary(s: &junit::Summary, details: bool) {
    let message = format!("{} tests, {} failures, {} errors, {} skipped", s.tests, s.failures, s.errors, s.skipped);
    if details {
        println!("{message}");
        for f in &s.failed {
            println!("{}  {} / {}  {}", f.kind, f.suite, f.name, f.message);
        }
    } else {
        eprintln!("xt: {message}");
    }
}

fn read_owned(state: &State, prefix: &str) -> Result<Stored> {
    let m = state.find_run(prefix)?;
    agent::check_run(state, &m)?;
    let stored = load(state, &m.id)?;
    if let Some((signed, _)) = crate::identity::record::report(state, &m.id)? {
        ensure!(serde_json::to_value(&stored.report)? == signed, "results differ from signed record");
    } else {
        ensure!(stored.report.object.is_none(), "missing signed artifact record");
    }
    Ok(stored)
}

pub fn results(state: &State, prefix: &str, json: bool) -> Result<i32> {
    let stored = read_owned(state, prefix)?;
    let r = &stored.report;
    if json {
        println!("{}", serde_json::to_string(&stored)?);
    } else {
        if let Some(s) = &r.summary {
            print_summary(s, true);
        }
        if r.omitted > 0 {
            println!("{} further failures in individual shard reports", r.omitted);
        }
        for p in &r.shards {
            println!("shard {}  {}  exit {}", p.index, p.run.as_deref().unwrap_or("unplaced"), p.exit);
        }
        if r.summary.is_none() && r.shards.is_empty() && r.artifacts.is_empty() && r.errors.is_empty() {
            println!("No matching reports");
        }
        if let Some(object) = &r.object {
            println!("{}  {}  {} bytes  {}", object.store, object.location, object.bytes, object.sha256);
        }
        for a in &r.artifacts {
            println!("{}  {}  {} bytes  {}", a.name, a.path, a.bytes, a.sha256);
        }
        for err in &r.errors {
            eprintln!("xt: {}", err.escape_debug());
        }
    }
    Ok(if r.errors.is_empty() { 0 } else { CANNOT_RUN })
}

fn cached(state: &State, report: &Report, object: &store::Object) -> Result<PathBuf> {
    let run = state.run_dir(&report.run);
    let dest = run.join("download");
    if dest.try_exists()? {
        ensure!(fs::symlink_metadata(&dest)?.is_dir(), "invalid artifact cache");
        return Ok(dest);
    }
    let staging = tempfile::tempdir_in(&run)?;
    let mut archive = zip::ZipArchive::new(object.download(&report.run)?)?;
    ensure!(archive.len() == report.artifacts.len() && archive.len() <= MAX_FILES, "invalid stored archive");
    let mut remaining = store::MAX_FILES_BYTES;
    for a in &report.artifacts {
        ensure!(valid_name_for_artifact(&a.name) && paths::literal(&a.path), "invalid stored artifact");
        remaining = remaining.checked_sub(a.bytes).context("artifact byte limit")?;
        let entry = archive.by_name(&format!("artifacts/{}/{}", a.name, a.path))?;
        ensure!(
            entry.is_file()
                && !entry.is_symlink()
                && entry.size() == a.bytes
                && entry.compression() == zip::CompressionMethod::Stored,
            "invalid stored artifact entry"
        );
        write_one(entry, a, &staging.path().join(&a.name))?;
    }
    // A concurrent reader may have published a complete cache first.
    match publish(staging, &dest) {
        Ok(path) => Ok(path),
        Err(_) if fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) => Ok(dest),
        Err(e) => Err(e),
    }
}

pub fn artifact(state: &State, prefix: &str, name: &str, out: Option<&Path>, json: bool) -> Result<i32> {
    ensure!(valid_name_for_artifact(name), "invalid artifact name");
    let stored = read_owned(state, prefix)?;
    let entries: Vec<_> = stored.report.artifacts.iter().filter(|a| a.name == name).collect();
    ensure!(!entries.is_empty(), "no artifact named {name}");
    let root = match &stored.report.object {
        Some(object) => cached(state, &stored.report, object)?,
        None => stored.artifact_root.context("this run has no artifacts")?,
    };
    let staging = out
        .map(|dir| -> Result<_> {
            let parent = dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
            fs::create_dir_all(parent)?;
            Ok(tempfile::tempdir_in(parent)?)
        })
        .transpose()?;
    for a in &entries {
        let src = paths::open(&root, &format!("{name}/{}", a.path))?;
        if let Some(tmp) = &staging {
            write_one(src, a, tmp.path())?;
        } else {
            ensure!(hash_copy(src, std::io::sink(), a.bytes)? == a.sha256, "artifact digest mismatch for {:?}", a.path);
        }
    }
    let path = match (staging, out) {
        (Some(tmp), Some(dest)) => publish(tmp, dest)?,
        _ => root.join(name),
    };
    if json {
        println!(
            "{}",
            serde_json::json!({"version":1,"run":stored.report.run,"name":name,"directory":path,"files":entries})
        );
    } else {
        println!("{}", path.display());
    }
    Ok(0)
}
