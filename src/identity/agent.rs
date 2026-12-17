//! Agent grants live on the signed roster. Only public identifiers go to disk.
use super::{decode, directory, hex, key, latest, pin, update, verifying_key};
use crate::{
    config::{self, Config},
    duration,
    state::{RunMeta, State},
    time,
};
use anyhow::{Context, Result, ensure};
use ring::signature::Ed25519KeyPair;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};
use zeroize::Zeroizing;

// Only trusted client subprocesses (MCP requests and direct worker
// channels) can inherit the credential. They consume it at startup.
static CLIENT_KEY: OnceLock<Zeroizing<Vec<u8>>> = OnceLock::new();

pub fn client_credential(cmd: &mut std::process::Command) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    if present() {
        let value = CLIENT_KEY.get().context("missing client agent credential")?;
        cmd.env("XT_KEY", std::ffi::OsStr::from_bytes(value));
    }
    Ok(())
}

static KEY: OnceLock<Option<Arc<Ed25519KeyPair>>> = OnceLock::new();

/// Consume XT_KEY before git, providers or tools can inherit it.
///
/// # Safety
/// Call only at single-threaded process startup, before any other thread
/// or library can read the environment concurrently.
pub unsafe fn take_agent_key() {
    use std::os::unix::ffi::OsStringExt;
    let Some(value) = std::env::var_os("XT_KEY") else { return };
    // SAFETY: the caller guarantees exclusive access to the environment.
    unsafe { std::env::remove_var("XT_KEY") };
    let value = Zeroizing::new(value.into_vec());
    let parsed = std::str::from_utf8(&value)
        .ok()
        .and_then(|v| v.strip_prefix("xt1_"))
        .and_then(|s| decode::<32>(s).ok())
        .and_then(|seed| key::pair(Zeroizing::new(seed).as_slice()).ok());
    if parsed.is_some() {
        let _ = CLIENT_KEY.set(value);
    }
    let _ = KEY.set(parsed.map(Arc::new));
}

pub fn present() -> bool {
    KEY.get().is_some() || std::env::var_os("XT_KEY").is_some()
}

pub(super) fn signing_key() -> Result<Option<Arc<Ed25519KeyPair>>> {
    match KEY.get() {
        None => Ok(None),
        Some(k) => Ok(Some(k.clone().context("invalid XT_KEY")?)),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Principal {
    pub name: String,
    pub key: String,
    pub issuer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    // Omit the original default to preserve signed v2 roster bytes.
    #[serde(default, skip_serializing_if = "Period::lifetime")]
    pub period: Period,
    pub name: String,
    pub key: String,
    pub issuer: String,
    pub expires: u64,
    pub targets: Vec<String>,
    pub secrets: Vec<String>,
    pub budget_usd_micros: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Period {
    #[default]
    Lifetime,
    Monthly,
}

impl Period {
    fn lifetime(&self) -> bool {
        *self == Self::Lifetime
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Lifetime => "lifetime",
            Self::Monthly => "monthly",
        }
    }
}

/// Defaults for issuing a grant. Editing a template never changes a signed key.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub targets: Vec<String>,
    #[serde(default)]
    pub secrets: Vec<String>,
    pub budget: String,
    #[serde(default)]
    pub period: Period,
}

impl Grant {
    pub(super) fn check(&self) -> Result<()> {
        verifying_key(&self.key)?;
        verifying_key(&self.issuer)?;
        ensure!(config::valid_name(&self.name) && self.name.len() < 64, "invalid agent name");
        ensure!(
            !self.targets.is_empty() && self.targets.iter().all(|s| config::valid_name(s)),
            "invalid agent targets"
        );
        ensure!(self.secrets.iter().all(|s| config::valid_env_name(s) && s != "XT_KEY"), "invalid agent secrets");
        Ok(())
    }
    pub fn allows(&self, name: &str) -> bool {
        self.targets.iter().any(|s| s == name)
    }
    pub fn principal(&self) -> Principal {
        Principal { name: self.name.clone(), key: self.key.clone(), issuer: self.issuer.clone() }
    }
    pub fn stamp(&self, demand: &mut crate::admission::Demand) {
        demand.agent = Some(format!("agent-{}", self.key));
        demand.principal = Some(self.principal());
    }
    pub fn secret_allowed(&self, name: &str) -> bool {
        name != "XT_KEY" && (!crate::snapshot::looks_secret_name(name) || self.secrets.iter().any(|s| s == name))
    }
}

// An xtd session owner is delegated exactly one terminal, never the
// signing key. It must continue checking the original, unmodified grant.
static SESSION: OnceLock<Grant> = OnceLock::new();

pub fn live_grant(state: &State, principal: &Principal, target: &str) -> Result<Option<Grant>> {
    Ok(super::Authority::open(state)?
        .grant(&principal.key)
        .filter(|g| &g.principal() == principal && g.allows(target))
        .cloned())
}

fn session_message(grant: &Grant, lease: &crate::lease::Lease, command: &[String]) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&("crosstown/session/v1", grant, lease, command))?)
}

pub fn authorize_session(state: &State, lease: &crate::lease::Lease, command: &[String]) -> Result<Option<String>> {
    let Some(signer) = signing_key()? else { return Ok(None) };
    let grant = current(state)?.context("missing session grant")?;
    ensure!(Some(grant.principal()) == lease.principal && grant.allows(&lease.target), "wrong session grant");
    Ok(Some(hex(signer.sign(&session_message(&grant, lease, command)?).as_ref())))
}

pub fn accept_session(
    state: &State,
    lease: &crate::lease::Lease,
    command: &[String],
    signed_worker: bool,
) -> Result<()> {
    use std::io::Read;
    let Some(principal) = &lease.principal else { return Ok(()) };
    let grant = live_grant(state, principal, &lease.target)?.context("session grant revoked")?;
    let mut signature = String::new();
    let limit = if signed_worker { 128 } else { 129 };
    std::io::stdin().lock().take(limit).read_to_string(&mut signature)?;
    super::verify(&grant.key, &session_message(&grant, lease, command)?, &signature)?;
    ensure!(SESSION.set(grant).is_ok(), "session already authorised");
    Ok(())
}

pub fn current(state: &State) -> Result<Option<Grant>> {
    if let Some(expected) = SESSION.get() {
        let auth = super::Authority::open(state)?;
        ensure!(auth.grant(&expected.key) == Some(expected), "session grant changed or revoked");
        return Ok(Some(expected.clone()));
    }
    let Some(signer) = signing_key()? else { return Ok(None) };
    let auth = super::Authority::open(state)?;
    let grant = auth.grant(&key::public(&signer)).context("agent key is missing, expired or revoked")?;
    Ok(Some(grant.clone()))
}

// The run owner already polls for cancellation in the provider, SSH and
// local supervisor loops. Revalidate there without introducing another
// thread or signalling an owner from a saved PID.
static WATCH: OnceLock<(State, Grant)> = OnceLock::new();
pub fn watch(state: &State, grant: Option<&Grant>) {
    if let Some(grant) = grant {
        let _ = WATCH.set((State { root: state.root.clone() }, grant.clone()));
    }
}

pub fn revoked() -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some((state, grant)) = WATCH.get() else { return false };
    let now = time::now_us();
    if NEXT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| (old <= now).then_some(now.saturating_add(1_000_000)))
        .is_err()
    {
        return false;
    }
    !matches!(current(state),Ok(Some(g)) if &g==grant)
}

/// The guide is available before configuration. Only the issuing device
/// holds the grant's billing ledger. Never substitute a remote zero.
pub(crate) fn rules(json: bool) -> Result<i32> {
    const GUIDE: &str = include_str!("../../docs/agent-rules.md");
    let mut details = serde_json::Value::Null;
    if present() {
        let state = State::open()?;
        let grant = current(&state)?.context("expected an active agent grant")?;
        let local = issuing_device(&state, &grant)?;
        let usage = if local { Some(state.agent_usage_by_period()?.for_grant(&grant)) } else { None };
        if json {
            details = serde_json::json!({
                "name":grant.name,"expires":grant.expires,"period":grant.period,
                "budget_usd_micros":grant.budget_usd_micros,"issuing_device":local, "usage":usage
            });
        } else {
            println!(
                "Agent {} · expires at Unix time {} · {} budget {:.6} USD",
                grant.name,
                grant.expires,
                grant.period.label(),
                grant.budget_usd_micros as f64 / 1e6
            );
            if let Some(u) = usage {
                println!(
                    "Spent {:.6} USD · reserved {:.6} USD\n",
                    u.spent_usd_micros as f64 / 1e6,
                    u.held_usd_micros as f64 / 1e6
                );
            } else {
                println!("Check spending on the issuing device.\n");
            }
        }
    }
    if json {
        println!("{}", serde_json::json!({"version":1,"agent":details,"guide":GUIDE}));
    } else {
        print!("{GUIDE}");
    }
    Ok(0)
}

pub fn issuing_device(state: &State, grant: &Grant) -> Result<bool> {
    Ok(pin(&directory(state))?.is_some_and(|p| p.device == grant.issuer))
}

pub fn check_run(state: &State, m: &RunMeta) -> Result<()> {
    if let Some(g) = current(state)? {
        ensure!(m.demand.principal.as_ref() == Some(&g.principal()), "run belongs to another principal");
    }
    Ok(())
}

pub fn filter_env(state: &State, c: &mut std::process::Command) -> Result<()> {
    if let Some(grant) = current(state)? {
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_none_or(|k| !grant.secret_allowed(k)) {
                c.env_remove(k);
            }
        }
    }
    Ok(())
}

pub fn usd(text: &str) -> Result<u64> {
    let text = text.strip_suffix("usd").context("use a USD amount such as 5usd")?;
    let (dollars, frac) = text.split_once('.').unwrap_or((text, ""));
    ensure!(
        !dollars.is_empty()
            && !text.ends_with('.')
            && frac.len() <= 6
            && dollars.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit()),
        "invalid USD amount"
    );
    let fraction = format!("{frac:0<6}").parse::<u64>()?;
    dollars.parse::<u64>()?.checked_mul(1_000_000).and_then(|v| v.checked_add(fraction)).context("USD amount too large")
}

#[derive(clap::Subcommand)]
pub enum Action {
    /// Print a new agent's XT_KEY once. Keep stdout private.
    New {
        name: String,
        /// Target names or groups, expanded when the key is issued
        #[arg(long, value_delimiter = ',')]
        targets: Vec<String>,
        /// Secret environment names this agent may use
        #[arg(long, value_delimiter = ',')]
        secrets: Vec<String>,
        /// Key lifetime
        #[arg(long, default_value = "8h")]
        expires: String,
        /// USD limit (defaults to the configured template or 0usd)
        #[arg(long)]
        budget: Option<String>,
        /// Reset the limit on the first of each UTC month, or keep it for the key's life
        #[arg(long)]
        period: Option<Period>,
    },
    /// Display public grants and usage
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Remove a grant by name or public key
    Revoke { name: String },
}

fn issue(cfg: &Config, issuer: &str, action: Action) -> Result<(Grant, Zeroizing<String>)> {
    let Action::New { name, mut targets, mut secrets, expires, budget, period } = action else {
        anyhow::bail!("expected new")
    };
    let template = cfg.agents.get(&name);
    if let Some(t) = template {
        if targets.is_empty() {
            targets = t.targets.clone();
        }
        if secrets.is_empty() {
            secrets = t.secrets.clone();
        }
    }
    ensure!(!targets.is_empty(), "provide --targets or configure agents.{name}.targets");
    let budget = budget.as_deref().or_else(|| template.map(|t| t.budget.as_str())).unwrap_or("0usd");
    let period = period.or_else(|| template.map(|t| t.period)).unwrap_or_default();
    let mut names = std::collections::BTreeSet::new();
    for name in targets {
        names.extend(cfg.resolve(&name)?);
    }
    let ttl = duration::parse(&expires)?;
    ensure!(ttl > 0, "key lifetime must be positive");
    let seed = Zeroizing::new(key::random()?);
    let pair = key::pair(seed.as_slice())?;
    let g = Grant {
        name,
        key: key::public(&pair),
        issuer: issuer.to_owned(),
        expires: time::now_s().checked_add(ttl).context("expiry overflow")?,
        targets: names.into_iter().collect(),
        secrets,
        budget_usd_micros: usd(budget)?,
        period,
    };
    g.check()?;
    let mut secret = Zeroizing::new(String::with_capacity(68));
    secret.push_str("xt1_");
    secret.push_str(&Zeroizing::new(hex(seed.as_slice())));
    Ok((g, secret))
}

pub fn manage(state: &State, action: Action) -> Result<i32> {
    ensure!(!present(), "agent credentials cannot manage grants");
    let _guard = state.lock("identity.lock")?;
    let root = directory(state);
    let pin = pin(&root)?.context("run xt device init on the admin device first")?;
    let mut roster = latest(&root, &pin.admin)?;
    ensure!(roster.devices.contains(&pin.device), "device revoked");
    let mut token = None;
    match action {
        Action::Ls { json } => {
            let usage = state.agent_usage_by_period()?;
            let mut rows = Vec::new();
            for g in &roster.agents {
                let used = usage.for_grant(g);
                let active = roster.active(&g.key).is_some();
                if json {
                    rows.push(serde_json::json!({"grant":g,"active":active,"usage":used}));
                } else {
                    println!(
                        "{}  {}  {}  {} runs  {:.6} USD spent  {:.6} reserved  {:.6} {} budget  expires {}  targets {}",
                        g.name,
                        g.key,
                        if active { "active" } else { "expired" },
                        used.runs,
                        used.spent_usd_micros as f64 / 1e6,
                        used.held_usd_micros as f64 / 1e6,
                        g.budget_usd_micros as f64 / 1e6,
                        g.period.label(),
                        g.expires,
                        g.targets.join(",")
                    );
                }
            }
            if json {
                println!("{}", serde_json::json!({"version":1,"agents":rows}));
            }
            return Ok(0);
        }
        Action::New { .. } => {
            let (grant, secret) = issue(&Config::load()?, &pin.device, action)?;
            ensure!(!roster.agents.iter().any(|g| g.name == grant.name), "agent name already in use");
            roster.agents.push(grant);
            token = Some(secret);
        }
        Action::Revoke { name } => {
            let i = roster.agents.iter().position(|g| g.key == name || g.name == name).context("unknown agent")?;
            roster.agents.remove(i);
        }
    }
    roster.advance(&key::load(&pin.admin)?)?;
    update(&root, &pin, &roster)?;
    if let Some(secret) = token {
        println!("{}", secret.as_str());
    }
    Ok(0)
}

// Queue fields that can alter admission are authenticated separately from
// the socket frames. A new probe may update recovery observations only.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    targets: Vec<String>,
    digest: String,
    signature: String,
}

impl Proof {
    fn digest(grant: &Grant, t: &crate::state::Ticket, targets: &[String]) -> Result<String> {
        use ring::digest::{SHA256, digest};
        let data = serde_json::to_vec(&(
            "crosstown/agent-request/v1",
            grant,
            &t.id,
            t.pid,
            &t.workspace,
            &t.key,
            &t.demand,
            targets,
            t.timeout_secs,
            t.pay_after_us,
        ))?;
        Ok(hex(digest(&SHA256, &data).as_ref()))
    }
}

pub fn sign_request(state: &State, t: &crate::state::Ticket) -> Result<()> {
    let Some(signer) = signing_key()? else { return Ok(()) };
    let grant = current(state)?.context("missing agent grant")?;
    ensure!(
        Some(grant.principal()) == t.demand.principal && t.eligible.iter().all(|n| grant.allows(n)),
        "invalid agent request"
    );
    let digest = Proof::digest(&grant, t, &t.eligible)?;
    let signature = hex(signer.sign(digest.as_bytes()).as_ref());
    let proof = Proof { targets: t.eligible.clone(), digest, signature };
    crate::state::write_atomic(&state.run_dir(&t.id).join("agent-request.json"), &serde_json::to_vec(&proof)?)?;
    Ok(())
}

pub fn verify_request(state: &State, t: &crate::state::Ticket, grant: &Grant) -> Result<()> {
    let proof: Proof = super::read(&state.run_dir(&t.id).join("agent-request.json"))?;
    ensure!(
        t.demand.principal.as_ref() == Some(&grant.principal())
            && t.eligible.iter().all(|n| proof.targets.contains(n) && grant.allows(n))
            && proof.digest == Proof::digest(grant, t, &proof.targets)?,
        "agent request changed"
    );
    super::verify(&grant.key, proof.digest.as_bytes(), &proof.signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{Authority, Pin, Roster, Signer, Verifier, install};

    #[test]
    fn issue_named_monthly_template_and_reject_changed_period() {
        let cfg=Config::parse("[targets.here]\nkind='local'\n[agents.build]\ntargets=['here']\nsecrets=['NPM_TOKEN']\nperiod='monthly'\nbudget='5usd'").unwrap();
        let admin = key::ephemeral().unwrap();
        let issuer = key::public(&key::ephemeral().unwrap());
        let (g, _) = issue(
            &cfg,
            &issuer,
            Action::New {
                name: "build".into(),
                targets: vec![],
                secrets: vec![],
                expires: "960h".into(),
                budget: None,
                period: None,
            },
        )
        .unwrap();
        assert_eq!(g.period, Period::Monthly);
        assert_eq!(g.budget_usd_micros, 5_000_000);
        assert_eq!(g.targets, ["here"]);
        assert_eq!(g.secrets, ["NPM_TOKEN"]);
        let mut r = Roster::signed(&admin, 1, vec![issuer]).unwrap();
        r.agents.push(g);
        r.advance(&admin).unwrap();
        r.check(&key::public(&admin)).unwrap();
        r.agents[0].period = Period::Lifetime;
        assert!(r.check(&key::public(&admin)).is_err());
    }

    #[test]
    fn issue_expands_targets_and_retains_the_agent_through_a_pairing_change() {
        let admin = key::ephemeral().unwrap();
        let device = key::ephemeral().unwrap();
        let issuer = key::public(&device);
        let p = Pin { admin: key::public(&admin), device: issuer.clone() };
        let cfg = Config::parse("[targets.here]\nkind='local'\n[groups]\nmine=['here']").unwrap();
        let (grant, token) = issue(
            &cfg,
            &issuer,
            Action::New {
                name: "ios-builds".into(),
                targets: vec!["mine".into(), "here".into()],
                secrets: vec!["ASC_API_KEY".into()],
                expires: "8h".into(),
                budget: Some("5.000001usd".into()),
                period: None,
            },
        )
        .unwrap();
        assert_eq!(grant.targets, ["here"]);
        assert_eq!(grant.budget_usd_micros, 5_000_001);
        assert!(grant.secret_allowed("ASC_API_KEY") && !grant.secret_allowed("UNLISTED_TOKEN"));
        let seed = decode::<32>(token.strip_prefix("xt1_").unwrap()).unwrap();
        let mut signer = Signer { key: key::pair(&seed).unwrap().into(), sequence: 0 };
        assert_eq!(grant.key, key::public(&signer.key));
        let dir = tempfile::tempdir().unwrap();
        let state = State::at(dir.path().to_owned()).unwrap();
        let mut roster = Roster::signed(&admin, 1, vec![issuer]).unwrap();
        roster.agents.push(grant.clone());
        roster.advance(&admin).unwrap();
        install(&state, &p, &roster).unwrap();
        assert!(!serde_json::to_string(&roster).unwrap().contains(&token[4..]));
        let mut auth = Authority::open(&state).unwrap();
        let mut verifier = Verifier::new().unwrap();
        let signed = signer.sign("wait", &verifier.challenge).unwrap();
        assert_eq!(verifier.check(signed, &auth).unwrap(), "wait");
        assert_eq!(verifier.grant(&auth), Some(&grant));
        let mut advance = |r: &mut Roster| {
            r.advance(&admin).unwrap();
            update(&directory(&state), &p, r).unwrap();
            auth.refresh().unwrap();
            verifier.permitted(&auth)
        };
        roster.devices.push(key::public(&key::ephemeral().unwrap()));
        assert!(advance(&mut roster));
        roster.agents[0].expires = 1;
        assert!(!advance(&mut roster));
        roster.agents.clear();
        assert!(!advance(&mut roster));
    }

    #[test]
    fn price_has_a_currency_and_never_rounds_unrepresentable_amounts() {
        assert_eq!(usd("0.3usd").unwrap(), 300_000);
        assert_eq!(usd("0usd").unwrap(), 0);
        for invalid in ["5", "5eur", "-1usd", "NaNusd", "0.0000009usd", "1e8usd", "18446744073710usd"] {
            assert!(usd(invalid).is_err(), "{invalid}");
        }
    }
}
