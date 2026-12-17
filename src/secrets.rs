//! Values are fetched after admission, never part of a ticket, provider
//! dispatch, target config, argument vector or signed record.
use crate::{
    config::{self, Target},
    identity::agent::Grant,
    kind::EnvSet,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    io::{self, IsTerminal, Read},
};
use zeroize::Zeroizing;

// The slash in the private account prefix is not valid in a run
// secret name. Keep provider credentials in their own vault service.
fn service(name: &str) -> &'static str {
    if name.starts_with("provider-login/v1/") { "crosstown.provider-login.v1" } else { "crosstown.run-secrets.v1" }
}
const LIMIT: usize = 16 * 1024;

#[derive(clap::Subcommand)]
pub enum Action {
    /// Read a UTF-8 value verbatim from a pipe or file, including any final newline
    Set { name: String },
    /// Delete this run secret from the system keychain
    Remove { name: String },
}

pub(crate) fn valid(name: &str) -> bool {
    name.len() <= 128
        && config::valid_env_name(name)
        && !name.starts_with("XT_")
        && !name.starts_with("DYLD_")
        && !name.starts_with("LD_")
        && !matches!(
            name,
            "PATH"
                | "HOME"
                | "BASH_ENV"
                | "ENV"
                | "SHELLOPTS"
                | "BASHOPTS"
                | "IFS"
                | "PS4"
                | "CDPATH"
                | "PROMPT_COMMAND"
        )
}

fn check(value: &[u8]) -> Result<&str> {
    ensure!(
        !value.is_empty() && value.len() <= LIMIT && !value.contains(&0),
        "secret must be 1 to 16384 bytes without NUL"
    );
    std::str::from_utf8(value).context("secret must be UTF-8")
}

pub fn manage(action: Action) -> Result<i32> {
    match action {
        Action::Set { name } => {
            ensure!(valid(&name), "invalid or reserved secret name");
            ensure!(!io::stdin().is_terminal(), "pipe a secret or redirect a file to stdin");
            let mut bytes = Zeroizing::new(Vec::with_capacity(LIMIT + 1));
            io::stdin().lock().take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
            store::save(&name, check(&bytes)?)?;
        }
        Action::Remove { name } => {
            ensure!(valid(&name), "invalid or reserved secret name");
            store::remove(&name)?;
        }
    }
    Ok(0)
}

#[cfg(target_os = "macos")]
pub(crate) mod store {
    use super::*;
    use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};
    pub fn save(name: &str, value: &str) -> Result<()> {
        Ok(set_generic_password(service(name), name, value.as_bytes())?)
    }
    pub fn read(name: &str) -> Result<Zeroizing<Vec<u8>>> {
        Ok(Zeroizing::new(get_generic_password(service(name), name)?))
    }
    pub fn read_before(
        name: &str,
        deadline: Option<std::time::Instant>,
        interruptible: bool,
    ) -> Result<Zeroizing<Vec<u8>>> {
        crate::proc::check_wait(deadline, interruptible)?;
        let key = read(name)?;
        crate::proc::check_wait(deadline, interruptible)?;
        Ok(key)
    }
    pub fn remove(name: &str) -> Result<()> {
        Ok(delete_generic_password(service(name), name)?)
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) mod store {
    use super::*;
    use std::{
        process::Command,
        time::{Duration, Instant},
    };
    fn tool(
        args: &[&str],
        name: &str,
        input: Option<&[u8]>,
        deadline: Option<Instant>,
        interruptible: bool,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let limit = Instant::now() + Duration::from_secs(10);
        let out = crate::proc::output(
            Command::new("/usr/bin/secret-tool").args(args).args(["service", service(name), "account", name]),
            input,
            Some(deadline.map_or(limit, |d| d.min(limit))),
            interruptible,
        )?;
        ensure!(out.status.success(), "secret service unavailable or key missing");
        Ok(Zeroizing::new(out.stdout))
    }
    pub fn save(name: &str, value: &str) -> Result<()> {
        // One JSON string preserves embedded and trailing newlines.
        let encoded = Zeroizing::new(serde_json::to_vec(value)?);
        tool(&["store", "--label", service(name)], name, Some(&encoded), None, true)?;
        Ok(())
    }
    pub fn read(name: &str) -> Result<Zeroizing<Vec<u8>>> {
        read_before(name, None, true)
    }
    pub fn read_before(name: &str, deadline: Option<Instant>, interruptible: bool) -> Result<Zeroizing<Vec<u8>>> {
        let encoded = tool(&["lookup"], name, None, deadline, interruptible)?;
        let value: String = serde_json::from_slice(&encoded)?;
        Ok(Zeroizing::new(value.into_bytes()))
    }
    pub fn remove(name: &str) -> Result<()> {
        tool(&["clear"], name, None, None, true)?;
        Ok(())
    }
}

pub(crate) fn provider_review(t: &Target) -> Option<serde_json::Value> {
    t.provider_secrets.as_ref().map(|allowed| serde_json::json!({"allowed":allowed,"defaults":t.secrets}))
}

pub fn policy(t: &Target, requested: &[String], grant: Option<&Grant>, tty: bool) -> Result<()> {
    // Never echo a malformed name. It may be a pasted assignment and
    // errors can become part of a durable request receipt.
    ensure!(t.secrets.iter().chain(requested).all(|name| valid(name)), "invalid or reserved secret name");
    if let Some(allowed) = &t.provider_secrets {
        let spec = t.job_provider.as_ref().context("provider_secrets requires an external executor")?;
        ensure!(!tty, "provider secrets are unavailable for interactive sessions");
        ensure!(
            allowed.len() <= 32 && allowed.iter().collect::<BTreeSet<_>>().len() == allowed.len(),
            "provider_secrets accepts up to 32 distinct names"
        );
        for name in allowed {
            ensure!(
                valid(name) && !matches!(name.as_str(), "PWD" | "TMPDIR" | "HOME" | "SHELL"),
                "invalid or reserved provider secret name"
            );
            ensure!(
                !spec.env.contains(name) && !t.env.contains_key(name) && !config::passes(&t.pass_env, name),
                "provider secret {name} conflicts with environment configuration"
            );
        }
        ensure!(requested.len() + t.secrets.len() <= 32, "too many secrets");
        for name in t.secrets.iter().chain(requested) {
            ensure!(allowed.contains(name), "secret {name:?} is outside this target's provider_secrets");
            ensure!(grant.is_none_or(|g| g.secrets.contains(name)), "agent has no grant for secret {name}");
        }
        return Ok(());
    }
    if requested.is_empty() && t.secrets.is_empty() {
        return Ok(());
    }
    ensure!(!tty, "keychain secrets are unavailable for interactive sessions");
    ensure!(!t.worker_guest(), "worker guests cannot receive keychain secrets");
    ensure!((t.in_place() || t.owned_worker()) && t.is_own(), "keychain secrets require an owned local or SSH target");
    ensure!(requested.len() + t.secrets.len() <= 32, "too many secrets");
    for name in t.secrets.iter().chain(requested) {
        ensure!(!t.env.contains_key(name), "secret {name} conflicts with target env");
        ensure!(grant.is_none_or(|g| g.secrets.contains(name)), "agent has no grant for secret {name}");
    }
    Ok(())
}

pub fn deliver(t: &Target, requested: &[String], grant: Option<&Grant>, tty: bool, env: &mut EnvSet) -> Result<()> {
    policy(t, requested, grant, tty)?;
    let names = t.secrets.iter().chain(requested).collect::<BTreeSet<_>>();
    if t.provider_secrets.is_some() {
        env.provider_secrets = Some(names.into_iter().cloned().collect());
        return Ok(());
    }
    inject(names, env, store::read)
}

fn inject(
    names: BTreeSet<&String>,
    env: &mut EnvSet,
    mut read: impl FnMut(&str) -> Result<Zeroizing<Vec<u8>>>,
) -> Result<()> {
    let mut bytes = 0;
    for name in names {
        let value = read(name).with_context(|| format!("cannot read secret {name} from the system keychain"))?;
        bytes += value.len();
        ensure!(bytes <= 65536, "secret values exceed 64 KiB");
        // The named secret overrides pass_env. Quoting never expands the value.
        env.literal.retain(|(k, _)| k != name);
        env.secrets.push((name.clone(), Zeroizing::new(check(&value)?.to_string())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_bytes_survive_a_private_shell_environment() {
        let value = b"one'\n$HOME $(false) \\ \ntwo\n";
        let name = "EXAMPLE".to_owned();
        let mut env = EnvSet::default();
        env.literal.push((name.clone(), "ambient".into()));
        inject(BTreeSet::from([&name]), &mut env, |_| Ok(Zeroizing::new(value.to_vec()))).unwrap();
        assert!(env.literal.is_empty());
        let mut script = env.script();
        script.push_str("printf '%s' \"$EXAMPLE\"");
        let result = std::process::Command::new("bash").args(["-c", &script]).output().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, value);
    }

    #[test]
    fn bounded_values_and_names() {
        for name in ["XT_KEY", "XT_RUN", "PATH", "LD_PRELOAD", "DYLD_INSERT_LIBRARIES", "BASH_ENV", "A=B", ""] {
            assert!(!valid(name));
        }
        assert!(valid("API_TOKEN"));
        for val in [b"".as_slice(), b"x\0y", &[0xff], &vec![42; LIMIT + 1]] {
            assert!(check(val).is_err());
        }
    }
}
