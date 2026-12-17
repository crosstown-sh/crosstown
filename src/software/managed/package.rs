//! Cache the original bytes under their digest. Copy into a private
//! descriptor while hashing, so a cache change cannot substitute the file
//! between verification and use. Never execute a package installer.
use super::*;
use std::{
    fs::File,
    io::{self, Seek, Write},
    os::unix::fs::PermissionsExt,
    time::Duration,
};

const MAX_BYTES: u64 = 512 << 20;
const MAX_UNPACKED: u64 = 2 << 30;

fn regular(path: &Path) -> Result<File> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    ensure!(
        file.metadata()?.is_file() && file.metadata()?.len() <= MAX_BYTES,
        "expected a regular tool file up to 512 MiB"
    );
    Ok(file)
}

fn bytes(mut from: impl Read, to: &mut File, pkg: &Package, check: &impl Fn() -> Result<()>) -> Result<()> {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 65536];
    let mut total = 0;
    loop {
        check()?;
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(total <= MAX_BYTES, "tool package exceeds 512 MiB");
        digest.update(&buf[..n]);
        to.write_all(&buf[..n])?;
    }
    ensure!(total > 0 && crate::identity::hex(digest.finish().as_ref()) == pkg.sha256, "tool checksum mismatch");
    to.rewind()?;
    Ok(())
}

fn fetch(to: &mut File, pkg: &Package, deadline: Option<Instant>, check: &impl Fn() -> Result<()>) -> Result<()> {
    if Path::new(&pkg.source).is_absolute() {
        return bytes(regular(Path::new(&pkg.source))?, to, pkg, check);
    }
    download(to, pkg, deadline, check, ureq::tls::TlsConfig::default())
}

fn download(
    to: &mut File,
    pkg: &Package,
    deadline: Option<Instant>,
    check: &impl Fn() -> Result<()>,
    tls: ureq::tls::TlsConfig,
) -> Result<()> {
    let max = Duration::from_secs(120);
    let timeout = deadline.map_or(max, |t| t.saturating_duration_since(Instant::now()).min(max));
    ensure!(!timeout.is_zero(), "tool download timed out");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .tls_config(tls)
        .timeout_global(Some(timeout))
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_recv_body(Some(Duration::from_secs(8)))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .build()
        .into();
    let mut response = agent
        .get(&pkg.source)
        .header("Accept-Encoding", "identity")
        .call()
        .map_err(|_| anyhow::anyhow!("tool download failed"))?;
    ensure!(response.status() == 200, "tool source returned status {}", response.status().as_u16());
    bytes(response.body_mut().as_reader(), to, pkg, check)
}

fn verified(cache: &Path, pkg: &Package, deadline: Option<Instant>, check: &impl Fn() -> Result<()>) -> Result<File> {
    let state = State { root: cache.to_owned() };
    let _guard = loop {
        check()?;
        if let Some(lock) = state.try_lock(&format!("{}.lock", pkg.sha256))? {
            break lock;
        }
        std::thread::sleep(Duration::from_millis(40));
    };
    let path = cache.join(&pkg.sha256);
    if fs::symlink_metadata(&path).is_ok() {
        let mut verified = tempfile::tempfile_in(cache)?;
        bytes(regular(&path)?, &mut verified, pkg, check)?;
        return Ok(verified);
    }
    let mut tmp = tempfile::NamedTempFile::new_in(cache)?;
    fetch(tmp.as_file_mut(), pkg, deadline, check)?;
    check()?;
    let mut verified = tempfile::tempfile_in(cache)?;
    bytes(tmp.as_file_mut(), &mut verified, pkg, check)?;
    tmp.persist_noclobber(path)?;
    Ok(verified)
}

fn mode(path: &Path, executable: bool) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(if executable { 0o500 } else { 0o400 }))?;
    Ok(())
}

pub(super) fn stage(
    cache: &Path,
    home: &Path,
    pkg: &Package,
    exe: &str,
    deadline: Option<Instant>,
    check: &impl Fn() -> Result<()>,
) -> Result<()> {
    let mut file = verified(cache, pkg, deadline, check)?;
    if matches!(pkg.format, Format::Binary) {
        fs::create_dir(home.join("bin"))?;
        let dst = home.join("bin").join(exe);
        let mut out = File::create_new(&dst)?;
        io::copy(&mut file, &mut out)?;
        return mode(&dst, true);
    }
    let mut zip = zip::ZipArchive::new(file)?;
    ensure!(zip.len() <= 32768, "too many files in tool archive");
    let mut left = MAX_UNPACKED;
    for i in 0..zip.len() {
        check()?;
        let mut entry = zip.by_index(i)?;
        let name = entry.name().trim_end_matches('/');
        ensure!(crate::results::paths::literal(name) && !entry.is_symlink(), "unsafe tool archive path");
        let Some(rel) = Path::new(name).strip_prefix(&pkg.prefix).ok() else { continue };
        if rel.as_os_str().is_empty() || entry.is_dir() {
            continue;
        }
        let bits = entry.unix_mode().unwrap_or(0);
        ensure!(entry.is_file() && matches!(bits & 0o170000, 0 | 0o100000), "expected regular tool file");
        let dst = home.join(rel);
        let expected = entry.size();
        left = left.checked_sub(expected).context("tool archive exceeds 2 GiB")?;
        fs::create_dir_all(dst.parent().context("missing parent")?)?;
        let mut output = File::create_new(&dst)?;
        let mut buf = [0u8; 65536];
        let mut written = 0;
        loop {
            check()?;
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            written += n as u64;
            ensure!(written <= expected, "tool file larger than declared");
            output.write_all(&buf[..n])?;
        }
        ensure!(written == expected, "incomplete tool archive");
        mode(&dst, bits & 0o111 != 0)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
