//! Optional delegated cgroup v2 containment on Linux. Only the supervisor
//! holding the original control descriptor can terminate this cgroup. A
//! recovery process can check emptiness but never kill by a saved path.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

const ROOT: &str = "/sys/fs/cgroup";

fn delegated(root: &Path, membership: &str) -> Option<PathBuf> {
    let rel = membership.lines().find_map(|s| s.strip_prefix("0::/"))?;
    if !rel.is_empty() && !rel.split('/').all(|p| !p.is_empty() && p != "." && p != "..") {
        return None;
    }
    Some(root.join(rel))
}

#[derive(Debug, Serialize, Deserialize)]
struct Identity {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Identity {
    fn verify(&self, root: &Path) -> Result<bool> {
        let rel = self.path.strip_prefix(root)?;
        ensure!(
            rel.components().all(|c| matches!(c, Component::Normal(_)))
                && rel.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("xt-run-")),
            "invalid cgroup record"
        );
        let meta = match fs::symlink_metadata(&self.path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // A missing mount or inaccessible delegation doesn't prove cleanup.
                ensure!(
                    self.path.parent().context("no cgroup parent")?.join("cgroup.events").is_file(),
                    "cgroup parent unavailable"
                );
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(meta.is_dir() && meta.dev() == self.dev && meta.ino() == self.ino, "cgroup identity changed");
        Ok(true)
    }
}

fn counter(path: &Path, name: &str) -> Option<u64> {
    fs::read_to_string(path).ok()?.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        if key == name { value.trim().parse().ok() } else { None }
    })
}

fn empty(path: &Path) -> Result<bool> {
    Ok(counter(&path.join("cgroup.events"), "populated").context("no cgroup population reading")? == 0)
}

pub fn verify_idle(record: &Path) -> Result<()> {
    check_idle(record, true)
}

pub fn check_idle(record: &Path, cleanup: bool) -> Result<()> {
    let raw = match fs::read(record) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    let id: Identity = serde_json::from_slice(&raw)?;
    if id.verify(Path::new(ROOT))? {
        ensure!(empty(&id.path)?, "cgroup still has processes without its supervisor");
        if cleanup {
            fs::remove_dir(&id.path)?;
        }
    }
    if cleanup {
        fs::remove_file(record)?;
    }
    Ok(())
}

#[derive(Debug)]
pub struct Group {
    identity: Identity,
    kill: File,
    record: PathBuf,
}

impl Group {
    /// The worker is still gated. A host without delegation or cgroup.kill
    /// keeps the process-group fallback. After recording intent, an error
    /// aborts the launch rather than running outside the new group.
    pub fn attach(pid: u32, record: &Path) -> Result<Option<Self>> {
        if !cfg!(target_os = "linux") {
            return Ok(None);
        }
        let membership = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let Some(parent) = delegated(Path::new(ROOT), &membership) else { return Ok(None) };
        use ring::rand::SecureRandom;
        let mut nonce = [0u8; 16];
        ring::rand::SystemRandom::new().fill(&mut nonce).map_err(|_| anyhow::anyhow!("no cgroup nonce"))?;
        let path = parent.join(format!("xt-run-{:032x}", u128::from_be_bytes(nonce)));
        if let Err(err) = fs::create_dir(&path) {
            if matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound | io::ErrorKind::ReadOnlyFilesystem
            ) {
                return Ok(None);
            }
            return Err(err.into());
        }
        let prepare = || -> Result<Option<Self>> {
            let meta = fs::metadata(&path)?;
            let identity = Identity { path: path.clone(), dev: meta.dev(), ino: meta.ino() };
            let open = |name: &str| OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(path.join(name));
            let (Ok(kill), Ok(mut procs)) = (open("cgroup.kill"), open("cgroup.procs")) else { return Ok(None) };
            ensure!(empty(&path)?, "new cgroup already populated");
            let mut marker = OpenOptions::new().write(true).create_new(true).mode(0o600).open(record)?;
            marker.write_all(&serde_json::to_vec(&identity)?)?;
            // cgroupfs expects the complete pid in one write.
            procs.write_all(format!("{pid}\n").as_bytes())?;
            Ok(Some(Self { identity, kill, record: record.to_owned() }))
        };
        let result = prepare();
        if !matches!(result, Ok(Some(_))) {
            let _ = fs::remove_dir(&path);
        }
        result
    }

    pub fn finish(mut self, receipt: &mut serde_json::Value) -> Result<()> {
        let path = &self.identity.path;
        ensure!(self.identity.verify(Path::new(ROOT))?, "active cgroup disappeared");
        if !empty(path)? {
            self.kill.write_all(b"1\n")?;
            let end = Instant::now() + Duration::from_secs(3);
            while !empty(path)? {
                ensure!(Instant::now() < end, "cgroup cleanup still pending");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        measurements(path, receipt);
        fs::remove_dir(path)?;
        fs::remove_file(&self.record)?;
        Ok(())
    }
}

fn measurements(path: &Path, receipt: &mut serde_json::Value) {
    receipt["containment"] = "cgroup_v2".into();
    if let Some(peak) =
        fs::read_to_string(path.join("memory.peak")).ok().and_then(|s| s.trim().parse::<u64>().ok()).filter(|n| *n > 0)
    {
        receipt["peak_bytes"] = peak.into();
        receipt["peak_source"] = "memory.peak".into();
    }
    if let Some(cpu) = counter(&path.join("cpu.stat"), "usage_usec") {
        receipt["cpu_us"] = cpu.into();
        receipt["cpu_source"] = "cpu.stat".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegation_is_confined_to_the_unified_hierarchy() {
        let root = Path::new(ROOT);
        assert_eq!(delegated(root, "0::/user.slice/demo"), Some(root.join("user.slice/demo")));
        assert_eq!(delegated(root, "0::/"), Some(root.to_owned()));
        for bad in ["0::/../../other", "0:://tmp", "0::/x/../a", "1:cpu:/foo"] {
            assert!(delegated(root, bad).is_none());
        }
    }

    #[test]
    fn identity_population_and_accounting_are_independent() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("xt-run-test");
        fs::create_dir(&path).unwrap();
        let meta = path.metadata().unwrap();
        let mut id = Identity { path: path.clone(), dev: meta.dev(), ino: meta.ino() };
        assert!(id.verify(temp.path()).unwrap());
        id.ino += 1;
        assert!(id.verify(temp.path()).is_err());
        assert!(empty(&path).is_err());
        fs::write(path.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        assert!(!empty(&path).unwrap());
        fs::write(path.join("cgroup.events"), "populated 0\n").unwrap();
        assert!(empty(&path).unwrap());
        let mut receipt = serde_json::json!({"peak_bytes":123});
        measurements(&path, &mut receipt);
        assert_eq!(receipt["peak_bytes"], 123);
        fs::write(path.join("memory.peak"), "12345\n").unwrap();
        fs::write(path.join("cpu.stat"), "usage_usec 6789\nsystem_usec 12\n").unwrap();
        measurements(&path, &mut receipt);
        assert_eq!(receipt["peak_bytes"], 12345);
        assert_eq!(receipt["cpu_us"], 6789);
    }
}
