//! Two wire formats and the built-in drivers, one resource lifecycle. JSON
//! values returned by a provider never become a command, path, option or template.
use super::{
    Claim, Spec,
    driver::{self, Created, Driver},
    endpoint::Fields,
    identifier,
};
use crate::{config::Target, proc, state::State, time};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

type Inventory = BTreeMap<String, Entry>;

pub(super) struct Entry {
    id: String,
    endpoint: Fields,
    lease: Option<String>,
    account: Option<String>,
}

impl Entry {
    pub fn matches(&self, t: &Target, id: &str, lease: &str) -> bool {
        self.id == id
            && self.lease.as_deref() == Some(lease)
            && t.machine.as_ref().is_some_and(|spec| self.account.as_ref() == Some(&spec.account))
    }
}

pub(super) fn program(argv: &[String]) -> Result<()> {
    ensure!(argv.first().is_some_and(|p| Path::new(p).is_absolute()), "provider program must be an absolute path");
    ensure!(argv.iter().all(|arg| !arg.contains('\0')), "invalid provider argument");
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cli {
    create: Vec<String>,
    list: Vec<String>,
    delete: Vec<String>,
    #[serde(default)]
    items: String,
    #[serde(default)]
    created: String,
    name: String,
    lease: String,
    account: String,
    id: String,
    pub(super) address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) host_keys: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) available: Option<String>,
}

impl Cli {
    pub(super) fn validate_alternatives(&self, t: &Target) -> Result<()> {
        ensure!(self.available.is_some(), "fallback offers require a CLI availability pointer");
        for (key, value) in &t.offer {
            if t.fallback_offers.iter().any(|other| other.get(key) != Some(value)) {
                let placeholder = format!("{{offer.{key}}}");
                ensure!(
                    self.list.contains(&placeholder) && self.create.contains(&placeholder),
                    "list and create must both use {placeholder} for fallback offers"
                );
            }
        }
        Ok(())
    }

    pub fn validate(&self, offer: &BTreeMap<String, String>, watchdog: bool) -> Result<()> {
        let mut create_keys = vec!["{account}", "{name}", "{lease}", "{expires_at}"];
        if watchdog {
            create_keys.push("{watchdog}");
        }
        for (args, keys) in [
            (&self.create, create_keys.as_slice()),
            (&self.list, &["{account}"][..]),
            (&self.delete, &["{account}", "{id}"][..]),
        ] {
            program(args)?;
            for &key in keys {
                ensure!(args[1..].iter().any(|s| s == key), "missing {key} provider argument");
            }
            for arg in &args[1..] {
                if arg.contains(['{', '}']) && !keys.contains(&arg.as_str()) {
                    ensure!(
                        arg.strip_prefix("{offer.")
                            .and_then(|s| s.strip_suffix('}'))
                            .is_some_and(|s| offer.contains_key(s)),
                        "unknown provider placeholder {arg}"
                    );
                }
            }
        }
        if let Some(pointer) = &self.available {
            ensure!(pointer.starts_with('/'), "invalid availability pointer");
        }
        for pointer in [&self.name, &self.address, &self.id, &self.lease, &self.account] {
            ensure!(pointer.starts_with('/'), "invalid provider field pointer");
        }
        for pointer in [&self.items, &self.created] {
            ensure!(pointer.is_empty() || pointer.starts_with('/'), "invalid provider document pointer");
        }
        Ok(())
    }
}

pub(super) enum Status {
    Present(String, Fields),
    Absent(u64),
    Pending,
}

pub(super) struct Client<'a> {
    target: &'a Target,
    offer: &'a BTreeMap<String, String>,
    spec: &'a Spec,
    deadline: Option<Instant>,
    interruptible: bool,
    driver: Option<Box<dyn Driver + 'a>>,
}

fn field(v: &Value, pointer: &str) -> Result<String> {
    let s = match v.pointer(pointer) {
        Some(Value::Number(n)) if n.is_u64() => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => bail!("provider omitted a required identifier"),
    };
    ensure!(identifier(&s), "invalid machine identifier");
    Ok(s)
}

impl<'a> Client<'a> {
    pub fn new(target: &'a Target, index: usize, deadline: Option<Instant>, interruptible: bool) -> Result<Self> {
        let spec = target.machine.as_ref().context("external provider is not configured")?;
        let offer = if index == 0 {
            &target.offer
        } else {
            target.fallback_offers.get(index - 1).context("unknown machine offer")?
        };
        let driver = spec
            .driver
            .map(|name| driver::open(name, driver::Call { target, spec, offer, deadline, interruptible }))
            .transpose()?;
        Ok(Self { target, spec, offer, deadline, interruptible, driver })
    }

    fn invoke(&self, argv: &[String], input: Option<&[u8]>, ignore_output: bool) -> Result<Value> {
        invoke(self.target, argv, &self.spec.env, input, self.deadline, self.interruptible, ignore_output)
    }

    fn protocol(&self, op: &str, claim: Option<&Claim>) -> Result<Value> {
        let mut request = json!({"version":1,"operation":op,"account":self.spec.account,"offer":self.offer});
        if let Some(c) = claim {
            request["name"] = json!(c.name);
            request["lease"] = json!(c.lease);
            request["id"] = json!(c.id);
            request["expires_at"] = json!(c.expires_at);
            if op == "acquire"
                && let Some(policy) = &c.watchdog
            {
                request["watchdog"] = json!(policy);
            }
        }
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        let v = self.invoke(self.spec.protocol.as_ref().context("missing protocol")?, Some(&bytes), false)?;
        ensure!(
            v["version"] == 1 && v["operation"] == op && v["account"] == self.spec.account && v["ok"] == true,
            "unconfirmed provider {op} response, expected v1 and the configured account"
        );
        if let Some(c) = claim {
            ensure!(v["name"] == c.name && v["lease"] == c.lease, "provider returned a different claim or lease");
        }
        Ok(v)
    }

    fn cli(&self, args: &[String], claim: Option<&Claim>, delete: bool) -> Result<Value> {
        let mut argv = vec![args[0].clone()];
        for arg in &args[1..] {
            let value = match arg.as_str() {
                "{account}" => self.spec.account.clone(),
                "{name}" => claim.context("missing claim")?.name.clone(),
                "{lease}" => claim.context("missing claim")?.lease.clone(),
                "{expires_at}" => claim.context("missing claim")?.expires_at.to_string(),
                "{watchdog}" => {
                    serde_json::to_string(claim.and_then(|c| c.watchdog.as_ref()).context("missing watchdog policy")?)?
                }
                "{id}" => claim.and_then(|c| c.id.clone()).context("missing machine id")?,
                _ if arg.starts_with("{offer.") => {
                    self.offer.get(&arg[7..arg.len() - 1]).context("missing offer value")?.clone()
                }
                _ => arg.clone(),
            };
            argv.push(value);
        }
        self.invoke(&argv, None, delete)
    }

    fn identity(&self, v: &Value) -> Result<(String, String)> {
        let (name, id) = self.spec.cli.as_ref().map_or(("/name", "/id"), |c| (c.name.as_str(), c.id.as_str()));
        Ok((field(v, name)?, field(v, id)?))
    }

    fn listed(&self, claim: &Claim) -> Result<Option<(String, Fields)>> {
        let mut list = self.list()?;
        if let Some(id) = &claim.id {
            ensure!(
                !list.iter().any(|(name, other)| name != &claim.name && &other.id == id),
                "provider machine was renamed"
            );
        }
        let Some(entry) = list.remove(&claim.name) else { return Ok(None) };
        ensure!(
            entry.matches(self.target, claim.id.as_ref().unwrap_or(&entry.id), &claim.lease),
            "provider machine id, account or lease changed"
        );
        Ok(Some((entry.id, entry.endpoint)))
    }

    pub fn list(&self) -> Result<Inventory> {
        self.report(false).map(|(inventory, _)| inventory)
    }

    // Capacity may disappear after a successful preflight. A create
    // failure remains an open obligation even if the next offer fits.
    pub fn preflight(&self) -> Result<(Inventory, bool)> {
        let (inventory, signal) = self.report(true)?;
        Ok((inventory, signal.unwrap_or(true)))
    }

    pub(super) fn check_capacity(&self) -> Result<Option<bool>> {
        self.report(true).map(|(_, signal)| signal)
    }

    fn report(&self, preflight: bool) -> Result<(Inventory, Option<bool>)> {
        if let Some(driver) = &self.driver {
            let mut machines = Inventory::new();
            // Only Crosstown's names can match a claim. Others stay unread.
            for m in driver.list()?.into_iter().filter(|m| super::machine_name(&m.name)) {
                let entry = Entry { id: m.id, endpoint: driver::listed_fields(), lease: m.lease, account: m.account };
                ensure!(machines.insert(m.name, entry).is_none(), "duplicate machine name");
            }
            // A built-in driver's provider refuses at creation, with an answer
            // that proves nothing started. It has no capacity to report first.
            return Ok((machines, None));
        }
        let (v, path) = if let Some(c) = &self.spec.cli {
            (self.cli(&c.list, None, false)?, c.items.as_str())
        } else {
            (self.protocol("list", None)?, "/machines")
        };
        self.parse_inventory(&v, path, preflight)
    }

    fn parse_inventory(&self, v: &Value, path: &str, preflight: bool) -> Result<(Inventory, Option<bool>)> {
        let items = v.pointer(path).and_then(Value::as_array).context("missing provider machine list")?;
        let mut machines = Inventory::new();
        for item in items {
            let (name, id) = self.identity(item)?;
            let (lease, account) =
                self.spec.cli.as_ref().map_or(("/lease", "/account"), |c| (c.lease.as_str(), c.account.as_str()));
            let entry = Entry {
                id,
                endpoint: Fields::read(item, self.spec),
                lease: item.pointer(lease).and_then(Value::as_str).map(str::to_owned),
                account: item.pointer(account).and_then(Value::as_str).map(str::to_owned),
            };
            ensure!(machines.insert(name, entry).is_none(), "duplicate machine name");
        }
        // Capacity only gates creation. A provider that is now full or
        // stopped reporting capacity must still let us inspect and clean up.
        let signal = match &self.spec.cli {
            Some(cli) => cli.available.as_deref().map(|key| v.pointer(key).unwrap_or(&Value::Null)),
            None => v.get("available"),
        };
        let available = match signal {
            _ if !preflight => None,
            Some(Value::Bool(ready)) => Some(*ready),
            None if self.target.fallback_offers.is_empty() => None,
            _ => bail!("provider did not confirm offer availability"),
        };
        Ok((machines, available))
    }

    pub fn create(&self, claim: &Claim) -> Result<Created> {
        if let Some(driver) = &self.driver {
            return driver.create(claim);
        }
        let (v, path) = if let Some(c) = &self.spec.cli {
            (self.cli(&c.create, Some(claim), false)?, c.created.as_str())
        } else {
            let v = self.protocol("acquire", Some(claim))?;
            ensure!(v["expires_at"] == claim.expires_at, "provider did not confirm expiry");
            (v, "")
        };
        let (name, id) = self.identity(v.pointer(path).context("missing created machine")?)?;
        ensure!(name == claim.name, "created machine does not match request");
        Ok(Created::Id(id))
    }

    /// Inspect a machine about to receive work. A built-in driver also
    /// registers this lease's SSH key and returns the endpoint it vouches for.
    pub fn connect(&self, claim: &Claim) -> Result<Status> {
        match &self.driver {
            Some(driver) => driver.inspect(claim, true),
            None => self.inspect(claim),
        }
    }

    pub fn inspect(&self, claim: &Claim) -> Result<Status> {
        if let Some(driver) = &self.driver {
            return driver.inspect(claim, false);
        }
        let max = claim.bound()?;
        let (id, endpoint) = if self.spec.cli.is_some() {
            match self.listed(claim)? {
                Some(m) => m,
                // A CLI listing can't distinguish an in-flight creation
                // from an absent resource. Never release that hold early.
                None if time::now_s() >= claim.expires_at => return Ok(Status::Absent(max)),
                None => return Ok(Status::Pending),
            }
        } else {
            let v = self.protocol("inspect", Some(claim))?;
            match v["state"].as_str() {
                Some("absent") => {
                    // Absent is a final provider receipt, including proof
                    // that no delayed create can succeed.
                    if let Some(id) = &claim.id {
                        ensure!(v["id"] == *id, "wrong receipt id");
                    }
                    let secs = match v.get("seconds") {
                        Some(n) => n.as_u64().context("invalid charge")?,
                        None => max,
                    };
                    ensure!(secs <= max && (secs > 0 || claim.id.is_none()), "invalid provider charge");
                    return Ok(Status::Absent(secs));
                }
                Some("pending") => return Ok(Status::Pending),
                Some("present") => (field(&v, "/id")?, Fields::read(&v, self.spec)),
                _ => bail!("invalid provider inspection state"),
            }
        };
        ensure!(claim.id.as_ref().is_none_or(|expected| *expected == id), "provider machine id changed");
        Ok(Status::Present(id, endpoint))
    }

    pub fn settle(&self, state: &State, claim: &Claim, cancel: bool) -> Result<u64> {
        if let Some(driver) = &self.driver
            && cancel
        {
            return driver.release(state, claim);
        }
        let id = match self.inspect(claim)? {
            Status::Absent(n) => return Ok(n),
            Status::Pending => bail!("provider has not confirmed machine state"),
            Status::Present(id, _) => id,
        };
        ensure!(cancel, "machine still exists, use xt cancel to release it");
        if let Some(cli) = &self.spec.cli {
            ensure!(claim.id.is_some(), "missing immutable machine id");
            self.cli(&cli.delete, Some(claim), true)?;
            ensure!(self.listed(claim)?.is_none(), "provider has not confirmed deletion");
            // Without a metered receipt charge from before create through
            // verified deletion, rounded up to the next full second.
            return Ok(time::now_s().saturating_sub(claim.started).saturating_add(1).min(claim.bound()?));
        }
        let mut known = claim.clone();
        known.id = Some(id.clone());
        let v = self.protocol("release", Some(&known))?;
        ensure!(v["id"] == id, "wrong release receipt");
        match self.inspect(&known)? {
            Status::Absent(n) => Ok(n),
            _ => bail!("machine release still pending"),
        }
    }
}

pub(super) fn invoke(
    target: &Target,
    argv: &[String],
    env: &[String],
    input: Option<&[u8]>,
    deadline: Option<Instant>,
    interruptible: bool,
    ignore_output: bool,
) -> Result<Value> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir("/")
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("LC_ALL", "C");
    crate::login::profile::adapter_env(target, &mut command, env, deadline, interruptible)?;
    let end = Instant::now() + Duration::from_secs(if interruptible { 30 } else { 12 });
    let out = proc::output_limited(
        &mut command,
        input,
        Some(deadline.map_or(end, |d| d.min(end))),
        interruptible,
        1024 * 1024,
    )?;
    ensure!(out.status.success(), "provider command failed ({})", out.status);
    if ignore_output {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&out.stdout).map_err(|_| anyhow::anyhow!("invalid provider JSON response"))
}

#[test]
fn parser_trial_machine_inventory() {
    let mut target: Target = serde_json::from_value(json!({"kind":"external"})).unwrap();
    target.machine = Some(serde_json::from_value(json!({"account":"test"})).unwrap());
    let client = Client::new(&target, 0, None, false).unwrap();
    let seed = br#"{"available":true,"machines":[{"name":"box","id":42,"account":"test","lease":"run","address":"localhost"}]}"#;
    crate::parser_trials::exercise(seed, |bytes| {
        let Ok(v) = serde_json::from_slice::<Value>(bytes) else { return false };
        let Ok((items, available)) = client.parse_inventory(&v, "/machines", true) else { return false };
        assert_eq!(available, v["available"].as_bool());
        assert_eq!(items.len(), v["machines"].as_array().unwrap().len());
        assert!(items.iter().all(|(name, item)| identifier(name) && identifier(&item.id)));
        true
    });
}
