//! A project GitHub App. Only the provider credential process or the
//! member's keychain can supply the signing key. Neither Git nor a runner
//! receives it. Project matching precedes admission and is repeated at dispatch.
mod setup;
use super::provider::{self, Destination};
use crate::{
    config::Target,
    credential::Bearer,
    http::{Api, Method},
    login::base64url,
    proc,
    snapshot::{self, Repo},
    time,
};
use anyhow::{Context, Result, bail, ensure};
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};
use serde_json::{Value, json};
pub(crate) use setup::{Setup, installation_slug, setup};
use std::{
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const API: &str = "https://api.github.com";
const KEY_LIMIT: usize = 16 * 1024;

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct App {
    pub client_id: String,
    pub installation_id: Option<u64>,
    key_command: Option<Vec<String>>,
}

impl App {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.client_id.is_empty()
                && self.client_id.len() <= 128
                && self.client_id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "invalid GitHub App client_id"
        );
        ensure!(self.installation_id != Some(0), "invalid installation_id");
        if let Some(command) = &self.key_command {
            ensure!(
                command.first().is_some_and(|p| Path::new(p).is_absolute())
                    && command.iter().all(|s| !s.contains(char::is_control)),
                "key_command requires an absolute executable and separate arguments"
            );
        }
        Ok(())
    }

    pub fn validate_target(&self, t: &Target) -> Result<()> {
        let repo = t.repo.as_deref().context("missing project repo")?;
        provider::repository(repo)?;
        ensure!(
            t.token_command.is_none()
                && t.token_env.is_none()
                && t.push_token_command.is_none()
                && t.push_token_env.is_none(),
            "choose either GitHub App or token credentials"
        );
        ensure!(
            t.credential_hosts.is_empty() && t.assume_private.is_none(),
            "GitHub App requires a verified private project and a single credential origin"
        );
        let api = t.api_url.as_deref().unwrap_or(API);
        if api == API {
            ensure!(t.push_url.is_none(), "GitHub App determines the push URL from repo");
        } else {
            // Offline integration with a local API and local Git server.
            // No system keychain access and no network Git destination.
            let local =
                api.strip_prefix("http://127.0.0.1:").and_then(|s| s.parse::<u16>().ok()).is_some_and(|p| p > 0);
            ensure!(
                local
                    && self.key_command.is_some()
                    && t.push_url.as_deref().is_some_and(
                        |p| Path::new(p).is_absolute() && provider::destination(p).ok() == Some(Destination::Local)
                    ),
                "GitHub App requires api.github.com and the project's HTTPS remote"
            );
        }
        if let Some(name) = &t.workflow {
            ensure!(
                crate::config::valid_name(name)
                    && !name.starts_with(['.', '-'])
                    && (name.ends_with(".yml") || name.ends_with(".yaml")),
                "invalid workflow filename"
            );
        }
        if let Some(branch) = &t.branch {
            ensure!(
                !branch.is_empty()
                    && branch
                        .split('/')
                        .all(|p| crate::config::valid_name(p) && !p.starts_with(['.', '-']) && !p.contains("..")),
                "invalid workflow branch"
            );
        }
        Ok(())
    }

    // '/' is disallowed in names for run secrets. The App key can never
    // be selected through --secret, a grant or a target's secrets list.
    fn account(&self) -> String {
        format!("github-app/{}", self.client_id)
    }

    fn key(&self, deadline: Option<Instant>, interruptible: bool) -> Result<RsaKeyPair> {
        proc::check_wait(deadline, interruptible)?;
        let key = if let Some(argv) = &self.key_command {
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..]).current_dir("/").env_clear().env("PATH", "/usr/bin:/bin");
            if let Some(home) = std::env::var_os("HOME") {
                cmd.env("HOME", home);
            }
            let out = proc::output_limited(&mut cmd, None, deadline, interruptible, KEY_LIMIT)?;
            let bytes = Zeroizing::new(out.stdout);
            ensure!(out.status.success(), "GitHub App key_command failed");
            bytes
        } else {
            crate::secrets::store::read_before(&self.account(), deadline, interruptible)
                .context("GitHub App signing key unavailable. Use xt setup github --target NAME --store-key")?
        };
        parse_key(&key)
    }

    fn signed_api(&self, base: &str, deadline: Option<Instant>, interruptible: bool) -> Result<Api> {
        let now = time::now_s();
        let jwt = jwt(&self.key(deadline, interruptible)?, &self.client_id, now)?;
        let api = Api::github_bearer(base, Bearer::fixed(jwt));
        if !interruptible {
            api.for_cleanup();
        }
        api.set_deadline(deadline);
        Ok(api)
    }

    fn issue(
        &self,
        base: &str,
        repo: &str,
        deadline: Option<Instant>,
        interruptible: bool,
    ) -> Result<(Zeroizing<String>, u64)> {
        let limit = Instant::now() + Duration::from_secs(30);
        let api = self.signed_api(base, Some(deadline.map_or(limit, |d| d.min(limit))), interruptible)?;
        let (owner, name) = repo.split_once('/').context("missing project")?;
        let (status, installation) = api.call(Method::Get, &format!("/repos/{repo}/installation"), None)?;
        ensure!(
            status == 200,
            "GitHub App installation lookup returned {status} for {repo}. Check xt setup github --target NAME"
        );
        let id = installation["id"].as_u64().filter(|n| *n != 0).context("missing installation id")?;
        ensure!(
            self.installation_id.is_none_or(|pin| pin == id)
                && installation["account"]["login"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(owner))
                && matches!(installation["target_type"].as_str(), Some("User" | "Organization"))
                && installation["suspended_at"].is_null(),
            "GitHub App installation does not match an active project owner"
        );
        let body = json!({"repositories":[name],"permissions":{"actions":"write","contents":"write"}});
        let (status, reply) = api.call(Method::Post, &format!("/app/installations/{id}/access_tokens"), Some(&body))?;
        ensure!(status == 201, "GitHub App token request returned {status} for {repo}");
        scoped(reply, repo)
    }
}

fn parse_key(bytes: &[u8]) -> Result<RsaKeyPair> {
    ensure!(bytes.len() <= KEY_LIMIT, "GitHub App signing key too large");
    let pem = std::str::from_utf8(bytes)?.trim();
    for label in ["PRIVATE KEY", "RSA PRIVATE KEY"] {
        if let Some(text) = pem
            .strip_prefix(&format!("-----BEGIN {label}-----"))
            .and_then(|s| s.strip_suffix(&format!("-----END {label}-----")))
        {
            let der = Zeroizing::new(super::base64_decode(text).context("invalid GitHub App key encoding")?);
            let key = if label == "PRIVATE KEY" { RsaKeyPair::from_pkcs8(&der) } else { RsaKeyPair::from_der(&der) };
            return key.map_err(|_| anyhow::anyhow!("invalid GitHub App RSA key"));
        }
    }
    bail!("expected a GitHub App RSA private key in PEM format")
}

fn jwt(key: &RsaKeyPair, issuer: &str, now: u64) -> Result<String> {
    let header = base64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = base64url(&serde_json::to_vec(&json!({"iat":now.saturating_sub(60),"exp":now+540,"iss":issuer}))?);
    let input = format!("{header}.{claims}");
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), input.as_bytes(), &mut signature)
        .map_err(|_| anyhow::anyhow!("GitHub App signing failed"))?;
    Ok(format!("{input}.{}", base64url(&signature)))
}

fn scoped(mut reply: Value, repo: &str) -> Result<(Zeroizing<String>, u64)> {
    let Value::String(value) = reply.get_mut("token").map(Value::take).unwrap_or_default() else {
        bail!("missing installation token")
    };
    let token = Zeroizing::new(value);
    ensure!(
        !token.is_empty() && token.len() <= 16384 && token.bytes().all(|c| c.is_ascii_graphic()),
        "invalid installation token"
    );
    ensure!(
        reply["repositories"].as_array().is_some_and(|r| r.len() == 1
            && r[0]["full_name"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(repo))
            && r[0]["private"] == true),
        "installation token must cover only the private project {repo}"
    );
    let permissions = reply["permissions"].as_object().context("missing installation permissions")?;
    let minimal = permissions
        .iter()
        .all(|(name, v)| matches!(name.as_str(), "contents" | "actions") || (name == "metadata" && v == "read"));
    ensure!(
        minimal && reply["permissions"]["actions"] == "write" && reply["permissions"]["contents"] == "write",
        "unexpected installation permissions"
    );
    let expiry = reply["expires_at"]
        .as_str()
        .filter(|s| {
            s.len() == 20
                && s.bytes()
                    .zip(b"0000-00-00T00:00:00Z")
                    .all(|(b, &c)| if c == b'0' { b.is_ascii_digit() } else { b == c })
        })
        .and_then(crate::http::parse_time)
        .context("invalid installation token expiry")?;
    ensure!(expiry <= time::now_s() + 3900, "unexpected installation token lifetime");
    Ok((token, expiry))
}

pub(super) fn git_credential(t: &Target, deadline: Option<Instant>) -> Result<Bearer> {
    let Some(app) = t.github_app.clone() else {
        return Ok(Bearer::fixed(t.push_token_source().fetch_before(deadline)?.value));
    };
    let repo = t.repo.clone().context("missing project")?;
    let base = t.api_url.clone().unwrap_or_else(|| API.into());
    Ok(Bearer::expiring(move |until, interruptible| app.issue(&base, &repo, until, interruptible)))
}

pub(crate) fn project(t: &Target, repo: &Repo, cwd: &Path) -> Result<()> {
    let enclosing;
    let repo = if repo.file_summary().is_some() {
        enclosing =
            snapshot::find_repo(cwd, repo.deadline)?.context("GitHub App requires files from its own project")?;
        &enclosing
    } else {
        repo
    };
    let expected = t.repo.as_deref().context("missing GitHub project")?;
    let origin = repo.git(["config", "--local", "--get-all", "remote.origin.url"], &[]).ok();
    let destination = origin.as_deref().and_then(|v| provider::destination(v).ok());
    ensure!(
        matches!(destination,Some(Destination::Github(name)) if name.eq_ignore_ascii_case(expected)),
        "GitHub App requires a checkout whose origin is github.com/{expected}"
    );
    Ok(())
}
