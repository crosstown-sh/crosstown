//! Provider authentication is distinct from credentials a command may request.
//! The stored entry is scoped to the configured recipient, not a target alias.
use crate::{
    config::{self, Config, Kind, Target},
    proc, secrets, time,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const MAX: usize = 16 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    pub token_env: Option<String>,
    pub oauth: Option<super::flow::OAuth>,
    pub(crate) helper: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Binding {
    pub provider: String,
    pub profile: Profile,
    key: String,
}

// Public metadata only. An entry without a known expiry can still be revoked.
pub(crate) enum Stored {
    Unavailable,
    Present(Option<u64>),
}
impl Stored {
    pub fn expires(&self) -> Option<u64> {
        match self {
            Self::Present(end) => *end,
            Self::Unavailable => None,
        }
    }
    pub fn status(&self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Present(Some(end)) if *end <= time::now_s() => "expired",
            Self::Present(_) => "stored",
        }
    }
}

pub(crate) struct Session {
    pub token: Zeroizing<String>,
    pub expires: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry<'a> {
    version: u8,
    account: &'a str,
    token: &'a str,
    expires: Option<u64>,
}

pub(crate) fn bind(cfg: &mut Config) -> Result<()> {
    for (name, provider) in &cfg.providers {
        let Some(profile) = &provider.login else { continue };
        ensure!(
            config::valid_name(name) && name.len() <= 128 && !name.starts_with(['-', '.']) && name != "circleci",
            "choose a provider name other than the built-in circleci for login"
        );
        if let Some(argv) = &profile.helper {
            ensure!(
                argv.first().is_some_and(|p| Path::new(p).is_absolute())
                    && argv.iter().all(|s| !s.contains(char::is_control)),
                "provider login helper needs an absolute executable and separate arguments"
            );
        }
        if let Some(oauth) = &profile.oauth {
            oauth.validate()?;
        }
        let mut kind = None;
        for target in cfg.targets.values_mut().filter(|t| t.provider_key() == name) {
            ensure!(*kind.get_or_insert(target.kind) == target.kind, "provider login {name} needs one connector type");
            let env = match target.kind {
                Kind::External => Some(&target.machine.as_ref().context("missing machine adapter")?.env),
                Kind::Executor => Some(&target.job_provider.as_ref().context("missing job adapter")?.env),
                Kind::Github | Kind::Circleci => {
                    ensure!(
                        profile.token_env.is_none()
                            && target.github_app.is_none()
                            && target.token_env.is_none()
                            && target.token_command.is_none()
                            && target.api_url.is_none()
                            && target.artifacts_url.is_none()
                            && target.credential_hosts.is_empty(),
                        "provider login needs the default CI API without other token sources or credential hosts"
                    );
                    if target.kind == Kind::Github {
                        ensure!(
                            target.push_url.is_none()
                                && target.push_token_command.is_none()
                                && target.push_token_env.is_none(),
                            "GitHub provider login uses the project's standard HTTPS repository"
                        );
                    }
                    None
                }
                _ => bail!("target kind does not support provider login"),
            };
            if let Some(vars) = env {
                let key = profile.token_env.as_ref().context("declare token_env for provider login")?;
                ensure!(
                    secrets::valid(key) && vars.iter().filter(|v| *v == key).count() == 1,
                    "login token_env must appear once in the adapter env list"
                );
            }
            // Changing the identity, endpoints or adapter executable must
            // never hand an existing credential to a different destination.
            let data = serde_json::to_vec(&(name, profile, target.kind.name(), &target.machine, &target.job_provider))?;
            let digest = ring::digest::digest(&ring::digest::SHA256, &data);
            target.login = Some(Binding {
                provider: name.clone(),
                profile: profile.clone(),
                key: format!("provider-login/v1/{}", crate::identity::hex(digest.as_ref())),
            });
        }
        ensure!(kind.is_some(), "provider login {name} needs a target");
    }
    Ok(())
}

pub(crate) fn configured<'a>(cfg: &'a Config, provider: &str) -> Result<&'a Binding> {
    cfg.targets
        .values()
        .filter_map(|t| t.login.as_ref())
        .find(|v| v.provider == provider)
        .context("no configured provider login, check [providers.NAME.login]")
}

pub(super) fn check_token(token: &str) -> Result<()> {
    ensure!(
        !token.is_empty()
            && token.len() <= MAX
            && token.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\')),
        "provider token must be one non-empty line of at most 16384 visible characters without quotes or backslashes"
    );
    Ok(())
}

impl Binding {
    pub(crate) fn fence(&self, state: &crate::state::State) -> Result<Option<crate::state::Lock>> {
        state.try_lock(&format!("login-change-{}.lock", self.provider))
    }

    pub fn same(&self, other: &Self) -> bool {
        self.key == other.key
    }
    pub(crate) fn summary(&self) -> serde_json::Value {
        serde_json::json!({"provider":self.provider,"method":if self.profile.oauth.is_some(){"oauth"}else{"stdin"},
            "storage":if self.profile.helper.is_some(){"helper"}else{"keychain"}})
    }

    // A trusted helper is optional on headless clients. The input and
    // response are bounded and no helper diagnostics reach run logs.
    fn helper(
        &self,
        action: &str,
        input: Option<&[u8]>,
        deadline: Option<Instant>,
        interruptible: bool,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let argv = self.profile.helper.as_ref().context("no helper")?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .args([action, &self.key])
            .current_dir("/")
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("LC_ALL", "C");
        let limit = Instant::now() + Duration::from_secs(10);
        let out = proc::output_limited(
            &mut cmd,
            input,
            Some(deadline.map_or(limit, |d| d.min(limit))),
            interruptible,
            MAX + 1024,
        )?;
        ensure!(out.status.success(), "credential helper failed");
        Ok(Zeroizing::new(out.stdout))
    }

    fn load(&self, deadline: Option<Instant>, interruptible: bool) -> Result<Session> {
        let bytes = if self.profile.helper.is_some() {
            self.helper("get", None, deadline, interruptible)?
        } else {
            secrets::store::read_before(&self.key, deadline, interruptible)?
        };
        let entry: Entry = serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid login entry"))?;
        ensure!(entry.version == 1 && entry.account == self.key, "wrong provider account");
        check_token(entry.token)?;
        ensure!(entry.expires.is_none_or(|n| n <= 253_402_300_799), "invalid login expiry");
        Ok(Session { token: Zeroizing::new(entry.token.to_owned()), expires: entry.expires })
    }

    // Status checks can report an expired entry without making an expired
    // token available to any caller.
    pub(crate) fn inspect(&self) -> Stored {
        match self.load(None, true) {
            Ok(session) => Stored::Present(session.expires),
            Err(_) => Stored::Unavailable,
        }
    }

    pub(crate) fn read(&self, deadline: Option<Instant>, interruptible: bool) -> Result<Session> {
        let session = self
            .load(deadline, interruptible)
            .map_err(|_| anyhow::anyhow!("provider credential unavailable, run xt login {}", self.provider))?;
        ensure!(session.expires.is_none_or(|end| end > time::now_s()), "login expired, run xt login {}", self.provider);
        Ok(session)
    }

    pub(super) fn save(&self, session: &Session) -> Result<()> {
        check_token(&session.token)?;
        ensure!(session.expires.is_none_or(|end| end > time::now_s()), "provider token already expired");
        let entry = Entry { version: 1, account: &self.key, token: &session.token, expires: session.expires };
        let encoded = Zeroizing::new(serde_json::to_string(&entry)?);
        if self.profile.helper.is_some() {
            self.helper("store", Some(encoded.as_bytes()), None, true)?;
        } else {
            secrets::store::save(&self.key, &encoded)?;
        }
        let back = self.load(None, true)?;
        ensure!(
            back.token == session.token && back.expires == session.expires,
            "provider login did not read back correctly"
        );
        Ok(())
    }

    pub(super) fn remove(&self) -> Result<()> {
        if self.profile.helper.is_some() {
            self.helper("erase", None, None, true)?;
        } else {
            secrets::store::remove(&self.key)?;
        }
        Ok(())
    }
}

pub(crate) fn adapter_env(
    t: &Target,
    command: &mut Command,
    keys: &[String],
    deadline: Option<Instant>,
    interruptible: bool,
) -> Result<()> {
    for key in keys {
        if let Some(login) = t.login.as_ref().filter(|a| a.profile.token_env.as_ref() == Some(key)) {
            let value = login.read(deadline, interruptible)?;
            command.env(key, value.token.as_str());
        } else {
            command.env(key, std::env::var_os(key).with_context(|| format!("missing provider variable {key}"))?);
        }
    }
    Ok(())
}

/// The same credential a built-in driver uses in process: the provider
/// login when its token_env names this variable, else the client's own
/// variable. Like an adapter, a configured login never falls back.
pub(crate) fn adapter_secret(
    t: &Target,
    key: &str,
    deadline: Option<Instant>,
    interruptible: bool,
) -> Result<Zeroizing<String>> {
    if let Some(login) = t.login.as_ref().filter(|a| a.profile.token_env.as_deref() == Some(key)) {
        return Ok(login.read(deadline, interruptible)?.token);
    }
    let value = std::env::var(key).ok().filter(|v| !v.is_empty());
    Ok(Zeroizing::new(value.with_context(|| format!("missing provider variable {key}"))?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_uses_profile_for_api_and_only_github_uses_it_for_git() {
        let dir = tempfile::tempdir().unwrap();
        let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-login-store.py");
        for (kind, extra) in [
            ("github", "runs_on='ubuntu-latest'"),
            (
                "circleci",
                "project='circleci/org/project'\ndefinition_id='demo'\npush_token_command='printf separate-push'",
            ),
        ] {
            let cfg = Config::parse(&format!(
                r#"
[providers.project.login]
helper=["/usr/bin/python3",{:?},{:?}]
[targets.ci]
provider="project"
kind="{kind}"
repo="org/project"
{extra}
"#,
                helper,
                dir.path()
            ))
            .unwrap();
            let bound = configured(&cfg, "project").unwrap();
            let target = cfg.target("ci").unwrap();
            // Reusing a profile name for a different connector cannot
            // select the previous credential.
            assert!(target.token_source().fetch().is_err());
            let token = format!("test-{kind}");
            bound.save(&Session { token: Zeroizing::new(token.clone()), expires: None }).unwrap();
            let source = target.token_source().fetch().unwrap();
            assert_eq!(source.value, token);
            assert_eq!(source.from, "xt login project");
            let push = target.push_token_source().fetch().unwrap();
            assert_eq!(push.value, if kind == "github" { token.as_str() } else { "separate-push" });
        }
    }
}
