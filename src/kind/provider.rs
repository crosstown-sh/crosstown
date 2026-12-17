//! What the provider kinds share: pushing the snapshot, polling, cache keys.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::Job;
use crate::{config::Target, http::Api, signals::Signals, snapshot::Snapshot};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Destination {
    Local,
    Github(String),
    Other,
}

pub(super) fn repository(repo: &str) -> Result<()> {
    let valid =
        |s: &str| !matches!(s, "" | "." | "..") && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b));
    ensure!(
        repo.split_once('/').is_some_and(|(owner, name)| valid(owner) && valid(name)),
        "expected a GitHub repository in owner/name form"
    );
    Ok(())
}

// Git recognizes scp syntax only when there is no slash before the colon.
// In particular, "alias:repo" is remote and "./alias:repo" is local.
pub(super) fn destination(raw: &str) -> Result<Destination> {
    ensure!(!raw.is_empty() && !raw.starts_with('-') && !raw.contains(char::is_control), "invalid push_url");
    let (host, path) = if let Some((scheme, rest)) = raw.split_once("://")
        && !scheme.contains('/')
    {
        ensure!(matches!(scheme, "ssh" | "git+ssh" | "ssh+git" | "https" | "file"), "unsupported push_url scheme");
        ensure!(!rest.contains(['?', '#', '\\', '%']), "ambiguous push_url");
        let (authority, path) = rest.split_once('/').context("missing push_url path")?;
        if scheme == "file" {
            ensure!(matches!(authority, "" | "localhost"), "file URLs must be local");
            return Ok(Destination::Local);
        }
        let url = url::Url::parse(raw)?;
        ensure!(
            url.password().is_none() && (scheme != "https" || !authority.contains('@')),
            "do not put credentials in push_url"
        );
        let host = url.host_str().context("missing push_url host")?;
        if host.trim_end_matches('.').eq_ignore_ascii_case("github.com") {
            let expected = if scheme == "https" { 443 } else { 22 };
            ensure!(url.port().is_none_or(|p| p == expected), "unexpected GitHub port");
        }
        (host.to_owned(), path)
    } else if let Some((addr, path)) = raw.split_once(':')
        && !addr.contains('/')
    {
        ensure!(!addr.is_empty() && !path.starts_with(':'), "unsupported git transport helper");
        (addr.rsplit('@').next().unwrap_or_default().to_owned(), path.trim_start_matches('/'))
    } else {
        return Ok(Destination::Local);
    };
    if !host.trim_end_matches('.').eq_ignore_ascii_case("github.com") {
        return Ok(Destination::Other);
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let repo = path.strip_suffix(".git").unwrap_or(path);
    repository(repo)?;
    Ok(Destination::Github(repo.into()))
}

pub fn ensure_private(
    t: &Target,
    push_url: &str,
    token: &str,
    github_api: &str,
    deadline: Option<Instant>,
) -> Result<()> {
    let dest = destination(push_url)?;
    if dest == Destination::Other {
        ensure!(
            t.assume_private.as_deref() == Some(push_url),
            "can't check this remote's privacy; set assume_private to the exact push_url after verifying it"
        );
    }
    let api = Api::github(github_api, token);
    api.set_deadline(deadline);
    let check = |repo: &str| -> Result<()> {
        repository(repo)?;
        let answer = api.get(&format!("/repos/{repo}")).with_context(|| format!("checking that {repo} is private"))?;
        ensure!(answer["private"] == true, "{repo} isn't private, so xt won't push your code there");
        if let Some(name) = answer["full_name"].as_str() {
            ensure!(name.eq_ignore_ascii_case(repo), "GitHub returned a different repository for {repo}");
        }
        Ok(())
    };
    if let Destination::Github(repo) = &dest {
        check(repo)?;
        if t.repo.as_ref().is_some_and(|r| r.eq_ignore_ascii_case(repo)) {
            return Ok(());
        }
    }
    // A separate workflow repository may also receive the command and settings.
    if let Some(repo) = &t.repo {
        check(repo)?;
    }
    Ok(())
}

/// Join a fetched file's path to the output directory, refusing anything that
/// would land outside it: an absolute path, `..`, or a symlink on the way.
pub fn safe_join(out: &Path, rel: &str) -> Result<PathBuf> {
    let mut dest = out.to_path_buf();
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.is_empty() || rel.starts_with('/') || parts.iter().any(|p| *p == ".." || p.contains('\\')) {
        bail!("refusing to write {rel:?}: not a plain relative path");
    }
    for p in &parts {
        dest.push(p);
        if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!("refusing to write {rel:?}: {} is a symlink", dest.display());
        }
    }
    Ok(dest)
}

/// Write one fetched file into the output directory.
pub fn write_fetched(out: &Path, rel: &str, data: &[u8]) -> Result<()> {
    let dest = safe_join(out, rel)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&dest, data).with_context(|| format!("can't write {}", dest.display()))
}

pub fn poll_every() -> Duration {
    let ms = std::env::var("XT_POLL_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(5000);
    Duration::from_millis(ms)
}

pub enum Interrupt {
    Stop,
    Deadline,
}

/// Sleep for a poll interval, waking early for a signal or the deadline.
pub fn pause(sig: &Signals, deadline: Option<Instant>, every: Duration) -> Option<Interrupt> {
    let end = Instant::now() + every;
    while Instant::now() < end {
        if sig.stop().is_some() {
            return Some(Interrupt::Stop);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Some(Interrupt::Deadline);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

pub fn note(job: &Job, text: &str) {
    if !job.quiet {
        eprintln!("xt: {text}");
    }
}

/// The cache settings for the workflow: mode, key and restore prefix.
pub fn cache_spec(job: &Job, snap: &Snapshot) -> (String, String, String) {
    let t = job.target;
    let arch = t.arch().unwrap_or_else(|| "any".into());
    let os = t.os().unwrap_or_else(|| "linux".into());
    let ws = job.workspace;
    match t.cache.as_deref() {
        Some("actions" | "restore") => {
            let files: Vec<String> = t
                .cache_key_files
                .iter()
                .map(|f| job.repo.and_then(|r| r.blob(&snap.commit, f)).unwrap_or_else(|| "-".into()))
                .collect();
            let prefix = format!("xt-{ws}-{os}-{arch}-");
            (String::from("actions"), format!("{prefix}{}", short_hash(&files.join(","))), prefix)
        }
        Some("sticky") => ("sticky".into(), format!("xt-{ws}-{os}-{arch}"), String::new()),
        _ => ("none".into(), String::new(), String::new()),
    }
}

fn short_hash(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:012x}", h & 0xffff_ffff_ffff)
}

/// A template with a shell script inlined at {{STEP}}, indented for a YAML block.
pub fn inline_step(template: &str, step: &str, indent: usize) -> String {
    let pad = " ".repeat(indent);
    let step = step.replace("{{COLLECT}}", &crate::command::quote(include_str!("collect.py")));
    let lines: Vec<String> = step
        .lines()
        .map(|l| {
            let tabs = l.len() - l.trim_start_matches('\t').len();
            if l.is_empty() { String::new() } else { format!("{pad}{}{}", "  ".repeat(tabs), &l[tabs..]) }
        })
        .collect();
    template.replace("{{STEP}}", &lines.join("\n"))
}

/// Standard base64 with padding.
pub fn base64_encode(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Standard base64, ignoring line breaks (how the contents API sends a file).
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

pub fn toml_to_json(v: toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => Value::Object(t.into_iter().map(|(k, v)| (k, toml_to_json(v))).collect()),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
    }
}

/// A started job consumes at least one billing unit, including a job whose
/// start and end timestamps have the same whole second.
pub fn job_seconds(job: &Value, end_field: &str) -> Option<u64> {
    let start = crate::http::parse_time(job["started_at"].as_str()?)?;
    let end = crate::http::parse_time(job[end_field].as_str()?)?;
    Some(end.checked_sub(start)?.max(1))
}

#[test]
fn parser_trial_git_destinations() {
    for seed in ["https://github.com/demo/project.git", "git@github.com:demo/project.git", "file:///tmp/demo"] {
        crate::parser_trials::exercise(seed.as_bytes(), |bytes| {
            let Ok(text) = std::str::from_utf8(bytes) else { return false };
            let Ok(dest) = destination(text) else { return false };
            assert!(!text.starts_with('-') && !text.contains(char::is_control));
            if let Destination::Github(repo) = dest {
                repository(&repo).unwrap();
                assert_eq!(destination(&format!("https://github.com/{repo}.git")).unwrap(), Destination::Github(repo));
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_base64() {
        assert_eq!(base64_decode("aGVs\nbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("eHQ=").unwrap(), b"xt");
        assert!(base64_decode("not base64!").is_none());
    }

    #[test]
    fn fetched_paths_stay_inside() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        assert!(safe_join(out, "a/b.xml").is_ok());
        for bad in ["../x", "a/../../x", "/etc/passwd", "", "a\\..\\x"] {
            assert!(safe_join(out, bad).is_err(), "{bad}");
        }
        std::fs::create_dir_all(out.join("real")).unwrap();
        std::os::unix::fs::symlink(out.join("real"), out.join("link")).unwrap();
        assert!(safe_join(out, "link/x").is_err());
    }

    #[test]
    fn git_paths_aliases_and_github_repositories() {
        for raw in [
            "https://github.com/o/r.git",
            "git@github.com:o/r.git",
            "github.com:o/r",
            "ssh://git@GitHub.com:22/o/r.git",
            "github.com:/o/r/",
        ] {
            assert_eq!(destination(raw).unwrap(), Destination::Github("o/r".into()), "{raw}");
        }
        for raw in ["alias:repo", "user@alias:repo", "ssh://alias/repo", "https://github.com.example/o/r"] {
            assert_eq!(destination(raw).unwrap(), Destination::Other, "{raw}");
        }
        for raw in ["./alias:repo", "/tmp/xt.git", "file:///tmp/xt.git", "../repo"] {
            assert_eq!(destination(raw).unwrap(), Destination::Local);
        }
        for raw in [
            "ext::helper",
            "https://github.com/a/b/../c",
            "https://github.com/o/r?x",
            "https://user:token@github.com/o/r",
            "ssh://github.com:123/o/r",
            "file://alias/repo",
        ] {
            assert!(destination(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn base64_round_trips() {
        for s in ["", "x", "xt", "xt!", "hello world", "it's\n\"quoted\""] {
            assert_eq!(base64_decode(&base64_encode(s.as_bytes())).unwrap(), s.as_bytes(), "{s}");
        }
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    }
}
