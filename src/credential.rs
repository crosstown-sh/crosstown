//! Where a target's token comes from: a command that prints it (`token_command`,
//! such as `gh auth token`), or else an environment variable. Never a file xt
//! writes, never a command line, never printed.

use std::{
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};

use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

/// Shared by Git and HTTP. Refresh before a new operation, never in
/// response to an uncertain write. A failed refresh cannot extend a grant.
#[derive(Clone)]
pub(crate) struct Bearer(Arc<Credential>);

type Issue = dyn Fn(Option<Instant>, bool) -> Result<(Zeroizing<String>, u64)> + Send + Sync;

enum Credential {
    Fixed(Zeroizing<String>),
    Expiring { issue: Box<Issue>, token: Mutex<Option<(Zeroizing<String>, u64)>> },
}

impl Bearer {
    pub fn fixed(value: String) -> Self {
        Self(Arc::new(Credential::Fixed(Zeroizing::new(value))))
    }

    pub fn expiring(
        issue: impl Fn(Option<Instant>, bool) -> Result<(Zeroizing<String>, u64)> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Credential::Expiring { issue: Box::new(issue), token: Mutex::new(None) }))
    }

    pub fn rotates(&self) -> bool {
        matches!(&*self.0, Credential::Expiring { .. })
    }

    pub fn get(&self, deadline: Option<Instant>, interruptible: bool) -> Result<Zeroizing<String>> {
        crate::proc::check_wait(deadline, interruptible)?;
        match &*self.0 {
            Credential::Fixed(value) => Ok(value.clone()),
            Credential::Expiring { issue, token } => {
                let mut cache = token.lock().map_err(|_| anyhow::anyhow!("credential unavailable"))?;
                if let Some((value, end)) = &*cache
                    && *end > crate::time::now_s() + 120
                {
                    return Ok(value.clone());
                }
                *cache = None;
                let (value, end) = issue(deadline, interruptible)?;
                anyhow::ensure!(end > crate::time::now_s() + 120, "provider issued a token too close to expiry");
                *cache = Some((value.clone(), end));
                Ok(value)
            }
        }
    }
}

pub struct Source<'a> {
    pub(crate) login: Option<&'a crate::login::profile::Binding>,
    pub command: Option<&'a str>,
    pub var: String,
}

pub struct Token {
    pub value: String,
    /// Where it came from, to name in messages.
    pub from: String,
}

impl Source<'_> {
    pub fn fetch(&self) -> Result<Token> {
        self.fetch_before(None)
    }

    pub fn fetch_before(&self, deadline: Option<Instant>) -> Result<Token> {
        crate::proc::check(deadline)?;
        if let Some(profile) = self.login {
            let session = profile.read(deadline, true)?;
            return Ok(Token { value: session.token.to_string(), from: format!("xt login {}", profile.provider) });
        }
        if let Some(cmd) = self.command {
            let limit = Instant::now() + Duration::from_secs(60);
            // A minute at most, and a stop ends it: a token command that hangs mustn't hold a run.
            let out = crate::proc::output(
                Command::new("sh").arg("-c").arg(cmd),
                None,
                Some(deadline.map_or(limit, |d| d.min(limit))),
                true,
            )
            .with_context(|| format!("running `{cmd}`"))?;
            if !out.status.success() {
                bail!("`{cmd}` failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
            let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if value.is_empty() {
                bail!("`{cmd}` printed no token");
            }
            return Ok(Token { value, from: format!("`{cmd}`") });
        }
        match std::env::var(&self.var) {
            Ok(v) if !v.is_empty() => Ok(Token { value: v, from: self.var.clone() }),
            _ => bail!("{} is unset", self.var),
        }
    }

    /// Why no token can be had, without running anything; None when one can.
    pub fn missing(&self) -> Option<String> {
        if self.login.is_some() || self.command.is_some() {
            return None;
        }
        let set = std::env::var(&self.var).is_ok_and(|v| !v.is_empty());
        (!set).then(|| format!("needs {}, which is unset", self.var))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_refresh_once_before_expiry_and_never_fall_back_to_a_stale_grant() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let issued = AtomicUsize::new(0);
        let bearer = Bearer::expiring(move |_, interruptible| {
            let n = issued.fetch_add(1, Ordering::SeqCst);
            assert_eq!(interruptible, n == 0);
            anyhow::ensure!(n < 2, "refresh refused");
            Ok((Zeroizing::new(format!("value{n}")), crate::time::now_s() + 3600))
        });
        let other = bearer.clone();
        let Credential::Expiring { token, .. } = &*bearer.0 else { unreachable!() };
        assert!(bearer.get(Some(Instant::now()), true).is_err());
        assert_eq!(bearer.get(None, true).unwrap().as_str(), "value0");
        assert_eq!(other.get(None, true).unwrap().as_str(), "value0");
        token.lock().unwrap().as_mut().unwrap().1 = crate::time::now_s() + 5;
        assert_eq!(other.get(None, false).unwrap().as_str(), "value1");
        assert_eq!(bearer.get(None, true).unwrap().as_str(), "value1");
        token.lock().unwrap().as_mut().unwrap().1 = crate::time::now_s() + 5;
        assert!(bearer.get(None, false).is_err());
        assert!(token.lock().unwrap().is_none());
    }

    #[test]
    fn a_command_wins_over_the_variable() {
        let s = Source { login: None, command: Some("printf ' abc \\n'"), var: "XT_TEST_NEVER_SET".into() };
        let t = s.fetch().unwrap();
        assert_eq!((t.value.as_str(), t.from.as_str()), ("abc", "`printf ' abc \\n'`"));
        assert!(s.missing().is_none());
    }

    #[test]
    fn failures_say_why() {
        let s = Source { login: None, command: Some("echo nope >&2; exit 3"), var: String::new() };
        assert!(s.fetch().err().unwrap().to_string().contains("nope"));
        let s = Source { login: None, command: Some("true"), var: String::new() };
        assert!(s.fetch().err().unwrap().to_string().contains("printed no token"));
        let s = Source { login: None, command: None, var: "XT_TEST_NEVER_SET".into() };
        assert_eq!(s.missing().unwrap(), "needs XT_TEST_NEVER_SET, which is unset");
    }
}
