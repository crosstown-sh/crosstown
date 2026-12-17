//! Cross-built workers travel in the same signed offer as the local client.
//! Never execute a foreign binary on the publisher or infer a path from uname.
use super::{
    feed::{Binary, MAX_BINARY, Release},
    *,
};
use crate::config;
use anyhow::bail;

fn component(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn platform(os: &str, arch: &str) -> Result<String> {
    ensure!(component(os) && component(arch), "invalid worker platform");
    Ok(format!("{os}-{}", config::worker_arch(arch)))
}

pub(super) fn valid_key(key: &str) -> bool {
    key.split_once('-').is_some_and(|(os, arch)| {
        component(os)
            && component(arch)
            && config::worker_arch(arch) == arch
            && (os, arch) != (config::host_os(), config::host_arch())
    })
}

// This record identifies a build for the publisher. Only the release
// signature and object digest establish trust in that build.
pub(super) fn identify(data: &[u8], version: &str) -> Result<String> {
    build(data, Some(version))?.context("missing xtd build identity, rebuild this worker with the release sources")
}

fn build(data: &[u8], version: Option<&str>) -> Result<Option<String>> {
    const PREFIX: &[u8] = b"crosstown/xtd-build/v1 ";
    let mut found = None;
    for at in memchr::memmem::find_iter(data, PREFIX) {
        let rest = &data[at + PREFIX.len()..];
        let Some(end) = memchr::memchr(b'\n', &rest[..rest.len().min(160)]) else { continue };
        let Ok(fields) = std::str::from_utf8(&rest[..end]) else { continue };
        let mut fields = fields.split(' ');
        let (Some(os), Some(arch), Some(protocol), Some(release), None) =
            (fields.next(), fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if !component(os) || !component(arch) {
            continue;
        }
        ensure!(protocol == crate::WORKER_PROTOCOL, "worker protocol mismatch");
        ensure!(version.is_none_or(|v| release == v), "worker build version mismatch");
        let key = platform(os, arch)?;
        ensure!(found.replace(key).is_none(), "ambiguous worker build");
    }
    Ok(found)
}

// Old installations predate the build record. Recognise only the native
// executable headers we can identify, and report this weaker evidence.
pub(crate) fn inspect(data: &[u8], os: &str, arch: &str) -> Result<&'static str> {
    let expected = platform(os, arch)?;
    if let Some(id) = build(data, None)? {
        ensure!(id == expected, "xtd is built for {id}, expected {expected}");
        return Ok("build_record");
    }
    ensure!(data.len() >= 64, "missing xtd build identity or executable header");
    let id =
        if data.starts_with(b"\x7fELF\x02\x01\x01") && matches!(u16::from_le_bytes(data[16..18].try_into()?), 2 | 3) {
            match u16::from_le_bytes(data[18..20].try_into()?) {
                183 => "linux-arm64",
                62 => "linux-x64",
                _ => bail!("unrecognised ELF worker CPU"),
            }
        } else if data.starts_with(b"\xcf\xfa\xed\xfe") && u32::from_le_bytes(data[12..16].try_into()?) == 2 {
            match u32::from_le_bytes(data[4..8].try_into()?) {
                0x0100000c => "macos-arm64",
                0x01000007 => "macos-x64",
                _ => bail!("unrecognised Mach-O worker CPU"),
            }
        } else {
            bail!("cannot identify this worker offline, verify it with xt targets --probe")
        };
    ensure!(id == expected, "xtd header is for {id}, expected {expected}");
    Ok("header_only")
}

pub(super) fn read(dir: &Path, name: &str, object: &Binary) -> Result<Vec<u8>> {
    checked_bytes(dir, name, object, 0o500)
}

pub(super) fn checked_bytes(dir: &Path, name: &str, object: &Binary, mode: u32) -> Result<Vec<u8>> {
    let mut f = regular(&dir.join(name))?;
    let m = f.metadata()?;
    ensure!(
        m.nlink() == 1 && m.mode() & 0o7777 == mode && m.len() == object.length && m.len() <= MAX_BINARY,
        "{name} release size or permissions mismatch"
    );
    let mut bytes = Vec::with_capacity(m.len() as usize);
    (&mut f).take(m.len() + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == m.len()
            && identity::hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref()) == object.sha256,
        "{name} release digest mismatch"
    );
    Ok(bytes)
}

fn read_worker(bin: &Path, r: &Release, key: &str, object: &Binary) -> Result<Vec<u8>> {
    checked_bytes(&r.worker_dir(bin)?, &format!("xtd-{key}"), object, if r.desktop.is_some() { 0o644 } else { 0o500 })
}

pub(super) fn check(dir: &Path, r: &Release) -> Result<()> {
    for (key, object) in &r.workers {
        let data = read_worker(dir, r, key, object)?;
        ensure!(identify(&data, &r.version)? == *key, "wrong worker platform for {key}");
    }
    Ok(())
}

pub(super) fn coverage(active: &Release, next: &Release) -> Result<()> {
    if let Some(missing) = active.workers.keys().find(|k| !next.workers.contains_key(*k)) {
        bail!("update would remove the installed {missing} worker, publish a complete release");
    }
    Ok(())
}

pub(crate) struct Selected {
    pub source: &'static str,
    pub bytes: Vec<u8>,
}

// Foreign workers in a desktop app are data, never local executables. The
// trusted executable pins each digest at build time. A moved app still works,
// and a different generation's resources cannot be silently substituted.
fn bundled(exe: &Path, key: &str, pins: Option<&str>) -> Result<Option<Selected>> {
    let Some(pins) = pins else { return Ok(None) };
    let mac = exe.ends_with("Contents/MacOS/xt") || exe.ends_with("Contents/MacOS/xtd");
    let portable = exe.ends_with("bin/xt") || exe.ends_with("bin/xtd");
    if !valid_key(key) || !(mac || portable) {
        return Ok(None);
    }
    let workers: std::collections::BTreeMap<String, Binary> = serde_json::from_str(pins)?;
    let Some(pin) = workers.get(key) else { return Ok(None) };
    let contents = exe.parent().and_then(Path::parent).context("missing app contents")?;
    let dir = contents.join(if mac { "Resources/Workers" } else { "libexec/crosstown" });
    ensure!(dir.canonicalize()? == dir, "unexpected app worker directory");
    let bytes = checked_bytes(&dir, &format!("xtd-{key}"), pin, 0o644)?;
    ensure!(identify(&bytes, env!("CARGO_PKG_VERSION"))? == key, "wrong app worker platform");
    Ok(Some(Selected { source: "app bundle", bytes }))
}

/// Resolve against this process's immutable generation, even if another
/// process already changed current. No network or PATH lookup is involved.
pub(crate) fn select(exe: &Path, os: &str, arch: &str) -> Result<Option<Selected>> {
    let key = platform(os, arch)?;
    let local = (os, config::worker_arch(arch)) == (config::host_os(), config::host_arch());
    let Some((_, release)) = installation(exe)? else {
        if !local {
            return bundled(exe, &key, option_env!("XT_APP_WORKER_PINS"));
        }
        let sibling = exe.with_file_name("xtd");
        return if sibling.is_file() {
            Ok(Some(Selected {
                source: "beside client",
                bytes: fs::read(sibling).context("can't read xtd beside xt")?,
            }))
        } else {
            Ok(None)
        };
    };
    let dir = exe.parent().context("missing release directory")?;
    if local {
        return Ok(Some(Selected { source: "beside client", bytes: read(dir, "xtd", &release.xtd)? }));
    }
    release
        .workers
        .get(&key)
        .map(|object| Ok(Selected { source: "signed release", bytes: read_worker(dir, &release, &key, object)? }))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn app_workers_require_the_compiled_digest_and_matching_platform() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?.join("Moved application.app/Contents");
        let dir = root.join("Resources/Workers");
        fs::create_dir_all(&dir)?;
        let exe = root.join("MacOS/xt");
        let arch = if config::host_arch() == "arm64" { "x86_64" } else { "aarch64" };
        let key = platform("linux", arch)?;
        let worker = format!("abc\0crosstown/xtd-build/v1 linux {arch} 1 {}\n", env!("CARGO_PKG_VERSION")).into_bytes();
        let file = dir.join(format!("xtd-{key}"));
        let pins = serde_json::json!({&key:{
            "sha256":identity::hex(ring::digest::digest(&ring::digest::SHA256, &worker).as_ref()),
            "length":worker.len()
        }})
        .to_string();
        let read = || bundled(&exe, &key, Some(&pins));
        assert!(read().is_err());
        fs::write(&file, &worker)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        let selected = read()?.context("missing worker")?;
        assert_eq!(selected.source, "app bundle");
        assert_eq!(selected.bytes, worker);
        assert!(bundled(&exe, &key, None)?.is_none());
        assert!(bundled(&exe, "linux-../x", Some(&pins))?.is_none());
        assert!(bundled(&root.join("other/xt"), &key, Some(&pins))?.is_none());
        let portable = tmp.path().canonicalize()?.join("Crosstown Linux");
        let extra = portable.join("libexec/crosstown");
        fs::create_dir_all(&extra)?;
        let target = extra.join(format!("xtd-{key}"));
        fs::copy(&file, &target)?;
        for name in ["bin/xt", "bin/xtd"] {
            let entry = portable.join(name);
            assert_eq!(bundled(&entry, &key, Some(&pins))?.unwrap().bytes, worker);
            assert!(bundled(&entry, &key, None)?.is_none());
        }
        fs::write(&target, vec![0; worker.len()])?;
        assert!(bundled(&portable.join("bin/xt"), &key, Some(&pins)).is_err());
        let other = "linux-other";
        fs::copy(&file, dir.join("xtd-linux-other"))?;
        assert!(bundled(&exe, other, Some(&pins.replace(&key, other))).is_err());
        let mut changed = worker.clone();
        changed[0] ^= 1;
        fs::write(&file, changed)?;
        assert!(read().is_err());
        fs::write(&file, &worker)?;
        let saved = dir.join("original");
        fs::rename(&file, &saved)?;
        symlink(&saved, &file)?;
        assert!(read().is_err());
        fs::remove_file(&file)?;
        fs::hard_link(&saved, &file)?;
        assert!(read().is_err());
        Ok(())
    }

    #[test]
    fn worker_identity_is_unique_and_matches_the_release() {
        let worker = b"xxx\0crosstown/xtd-build/v1 linux aarch64 1 0.9.0\n\xff";
        assert_eq!(identify(worker, "0.9.0").unwrap(), "linux-arm64");
        assert!(identify(worker, "0.9.1").is_err());
        assert!(identify(&worker.repeat(2), "0.9.0").is_err());
        assert!(identify(b"crosstown/xtd-build/v1 linux x86_64 2 0.9.0\n", "0.9.0").is_err());
        assert!(identify(b"crosstown/xtd-build/v1 ../dir x86_64 1 0.9.0\n", "0.9.0").is_err());
        for key in ["macos-../x", "linux-x86_64", "linux-aarch64", "-arm64", "linux-", "a-b/c", "a-b-c"] {
            assert!(!valid_key(key), "{key}");
        }
        assert!(!valid_key(&platform(config::host_os(), config::host_arch()).unwrap()));
    }
}
