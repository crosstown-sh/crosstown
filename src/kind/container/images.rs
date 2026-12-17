//! The owner supplies the only registry address. The caller pins both the
//! registry manifest and the executable image ID. Inspection never pulls.
use super::{Engine, engine, worker::valid_image};
use crate::{config::Target, proc, state::State};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    os::unix::process::CommandExt,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    pub(super) image: String,
    manifest: String,
    repository: String,
    arch: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    pub(super) manifest: String,
    pub(super) policy: String,
    pub(super) cached: bool,
}

fn repository(value: &str) -> bool {
    // Fully qualified DNS name and repository path. No tags, embedded
    // credentials, URL syntax, default registry, or CLI options.
    let Some((authority, path)) = value.split_once('/') else { return false };
    let host = if let Some((host, port)) = authority.split_once(':') {
        if !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().unwrap_or(0) == 0 {
            return false;
        }
        host
    } else {
        authority
    };
    let ascii = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let component = |s: &str, separators: &[u8]| {
        s.bytes().next().is_some_and(ascii)
            && s.bytes().last().is_some_and(ascii)
            && s.bytes().all(|b| ascii(b) || separators.contains(&b))
    };
    value.len() <= 255
        && host.contains('.')
        && host.split('.').all(|s| s.len() <= 63 && component(s, b"-"))
        && path.split('/').all(|s| component(s, b"._-"))
}

impl Source {
    pub(super) fn validate_all(entries: &[Self]) -> Result<()> {
        ensure!(entries.len() <= 128, "too many image sources");
        let mut unique = BTreeSet::new();
        for s in entries {
            ensure!(valid_image(&s.image) && valid_image(&s.manifest), "image sources require full SHA-256 pins");
            ensure!(
                repository(&s.repository),
                "expected a fully qualified image repository without tag or credentials"
            );
            ensure!(
                s.arch.len() <= 32
                    && !s.arch.is_empty()
                    && s.arch.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "invalid image architecture"
            );
            ensure!(unique.insert(&s.image), "duplicate image source");
        }
        Ok(())
    }

    pub(super) fn select<'a>(engine: &'a Engine, image: &str, manifest: &str, arch: Option<&str>) -> Result<&'a Self> {
        let source = engine
            .sources
            .iter()
            .find(|s| s.image == image && s.manifest == manifest)
            .context("image and manifest not approved by the engine owner")?;
        ensure!(arch.is_none_or(|a| a == source.arch), "approved architecture does not match target");
        Ok(source)
    }

    pub(super) fn for_target(t: &Target) -> Result<&Self> {
        Self::select(
            super::engine(t)?,
            t.image.as_deref().context("missing image")?,
            t.image_manifest.as_deref().context("missing manifest")?,
            t.arch.as_deref(),
        )
    }

    pub(super) fn hash(&self) -> Result<String> {
        Ok(crate::identity::hex(ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(self)?).as_ref()))
    }

    pub(super) fn arch(&self) -> &str {
        &self.arch
    }

    fn cached(&self, engine: &Engine, deadline: Option<Instant>) -> Result<bool> {
        let ids = engine.query(&["image", "ls", "--all", "--no-trunc", "--quiet"], deadline, true)?;
        ensure!(ids.lines().all(valid_image), "unrecognised local image listing");
        if !ids.lines().any(|id| id == self.image) {
            return Ok(false);
        }
        engine.check_image(&self.image, Some(&self.arch), deadline)?;
        Ok(true)
    }

    pub(super) fn inspect(&self, engine: &Engine, deadline: Option<Instant>) -> Result<Plan> {
        Ok(Plan { manifest: self.manifest.clone(), policy: self.hash()?, cached: self.cached(engine, deadline)? })
    }

    // Pulls run under the admitted job, never from an inventory request.
    // A second slot waits for the same image and checks the cache again.
    pub(super) fn prepare(
        &self,
        host: Host<'_>,
        approved: impl Fn() -> Result<()>,
        cancelled: impl Fn() -> bool,
    ) -> Result<bool> {
        let Host { work, engine, destination, deadline } = host;
        let end = Instant::now() + Duration::from_secs(900);
        let limit = Some(deadline.map_or(end, |d| d.min(end)));
        let check = || -> Result<()> {
            proc::check(limit)?;
            ensure!(!cancelled(), "image preparation cancelled");
            Ok(())
        };
        let state = State { root: work.to_owned() };
        let lock = format!("image-{}.lock", &self.image[7..]);
        let _guard = loop {
            check()?;
            if let Some(guard) = state.try_lock(&lock)? {
                break guard;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let recheck = || -> Result<()> {
            check()?;
            ensure!(engine.destination(limit, true)? == destination, "image engine changed");
            approved()?;
            check()
        };
        let cached = self.cached(engine, limit)?;
        recheck()?;
        if !cached {
            let arch = if self.arch == "x64" { "amd64" } else { &self.arch };
            let reference = format!("{}@{}", self.repository, self.manifest);
            let mut child = engine
                .cmd()
                .args(["image", "pull", "--quiet", "--platform", &format!("linux/{arch}"), &reference])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .context("cannot start image pull")?;
            let result = (|| -> Result<()> {
                loop {
                    check()?;
                    if let Some(status) = proc::reap_group(&mut child)? {
                        ensure!(status.success(), "approved image pull failed");
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            })();
            if let Err(err) = result {
                proc::terminate(&mut child);
                return Err(err);
            }
            check()?;
            let id = engine.query(&["image", "inspect", "--format", "{{.Id}}", &reference], limit, true)?;
            ensure!(id == self.image, "pulled manifest did not yield the pinned image");
            engine.check_image(&self.image, Some(&self.arch), limit)?;
            recheck()?;
        }
        Ok(!cached)
    }
}

pub(super) struct Host<'a> {
    pub(super) work: &'a Path,
    pub(super) engine: &'a Engine,
    pub(super) destination: &'a str,
    pub(super) deadline: Option<Instant>,
}

impl Plan {
    pub(super) fn verify(&self, target: &Target) -> bool {
        target.image_manifest.as_ref() == Some(&self.manifest) && engine::hex(&self.policy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, sync::Barrier};

    #[test]
    fn concurrent_slots_share_a_single_verified_pull() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let work = tmp.path().canonicalize()?;
        let client = work.join("client");
        let socket = work.join("fixture");
        fs::write(&client, include_str!("../../../tests/fake-container.py"))?;
        fs::set_permissions(&client, fs::Permissions::from_mode(0o700))?;
        fs::write(work.join("mode"), "slow-pull")?;
        let engine: Engine = toml::from_str(&format!("client={client:?}\nsocket={socket:?}"))?;
        let source = Source {
            image: format!("sha256:{}", "a".repeat(64)),
            manifest: format!("sha256:{}", "b".repeat(64)),
            arch: "arm64".into(),
            repository: "registry.example/team/runner".into(),
        };
        let destination = engine.destination(None, true)?;
        let start = Barrier::new(2);
        let slot = || {
            start.wait();
            source.prepare(
                Host { work: &work, engine: &engine, destination: &destination, deadline: None },
                || Ok(()),
                || false,
            )
        };
        std::thread::scope(|scope| -> Result<()> {
            let other = scope.spawn(slot);
            let first = slot()?;
            let second = other.join().unwrap()?;
            assert_ne!(first, second);
            Ok(())
        })?;
        let calls = fs::read_to_string(work.join("calls"))?;
        assert_eq!(calls.lines().filter(|s| *s == "pull").count(), 1);
        Ok(())
    }
}
