//! Fixed, read-only inventory profiles. Neither the catalogue nor a request
//! can supply executable paths, flags, API endpoints or response selectors.
use super::Hint;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    process::Command,
    time::{Duration, Instant},
};

// Commands are trusted build inputs. The separate public catalogue can
// only reference a reviewed profile by key, never assemble its arguments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile<'a> {
    argv: Vec<&'a str>,
    collection: Vec<&'a str>,
    total: Option<&'a str>,
    id: &'a str,
    #[serde(default)]
    id_suffix: bool,
    name: &'a str,
    name_tag: Option<[&'a str; 3]>,
    running: BTreeMap<&'a str, &'a str>,
    address: &'a str,
    #[serde(default)]
    networks: Vec<&'a str>,
    network_filter: Option<[&'a str; 2]>,
    #[serde(default)]
    comma_separated: bool,
    unavailable: &'a str,
}

static PROFILES: std::sync::LazyLock<BTreeMap<&str, Profile<'static>>> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("inventories.json")).expect("invalid bundled inventory profiles")
});

#[derive(Clone, Copy)]
pub(super) struct Cloud(&'static Profile<'static>);

impl<'de> Deserialize<'de> for Cloud {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let key = String::deserialize(d)?;
        PROFILES.get(key.as_str()).map(Self).ok_or_else(|| serde::de::Error::custom("unknown inventory profile"))
    }
}

impl Cloud {
    pub(super) fn description(self) -> Value {
        json!({"label":"Find running hosts","command":self.0.argv.join(" ")})
    }

    pub(super) fn read(self, inspect: Option<&str>, instance: Option<&str>) -> Result<Value> {
        ensure!(
            inspect.is_some() == instance.is_some(),
            Hint("Platform detection needs both the listed host and instance ID.")
        );
        if let Some(host) = inspect {
            ensure!(
                super::safe_host(host) && instance.is_some_and(identifier),
                Hint("Choose a listed instance and address.")
            );
        }
        let profile = self.0;
        // Never forward raw CLI errors or JSON parse errors to the browser.
        let hosts = profile.list().map_err(|_| Hint(profile.unavailable))?;
        if let Some((host, id)) = inspect.zip(instance) {
            let address = host.split_once('@').map_or(host, |(_, ip)| ip);
            let mut item = hosts
                .into_iter()
                .find(|item| item["instance"] == id && item["fields"]["host"] == address)
                .context(Hint("Instance or address changed. Find running hosts again."))?;
            item["fields"]["host"] = json!(host);
            return super::discovery::inspect_host(item, host);
        }
        Ok(json!({"version":1,"items":hosts,"next":null}))
    }
}

fn identifier(s: &str) -> bool {
    s.len() <= 128 && crate::config::valid_name(s) && s.starts_with(|c: char| c.is_ascii_alphanumeric())
}

fn rows<'a>(root: &'a Value, paths: &[&str], required: bool) -> Result<Vec<&'a Value>> {
    let mut rows = vec![root];
    for path in paths {
        let mut children = Vec::new();
        for row in rows {
            if let Some(array) = row.pointer(path).and_then(Value::as_array) {
                children.extend(array);
            } else {
                ensure!(!required, "missing inventory list");
            }
        }
        rows = children;
    }
    Ok(rows)
}

fn address(value: &str) -> Option<Ipv4Addr> {
    let ip = value.parse::<Ipv4Addr>().ok()?;
    let [a, b, _, _] = ip.octets();
    (a != 0
        && a < 224
        && !ip.is_loopback()
        && !ip.is_private()
        && !ip.is_link_local()
        && !(a == 100 && (64..=127).contains(&b)))
    .then_some(ip)
}

impl Profile<'_> {
    fn list(&self) -> Result<Vec<Value>> {
        let home = std::env::var_os("HOME").context("missing home")?;
        let path = std::env::var_os("PATH").context("missing search path")?;
        let paths = std::env::join_paths(std::env::split_paths(&path).filter(|p| p.is_absolute()))?;
        ensure!(!paths.is_empty(), "no absolute search path");
        let mut cmd = Command::new(self.argv[0]);
        cmd.args(&self.argv[1..])
            .current_dir(home)
            .env("PATH", paths)
            .env("AWS_PAGER", "")
            .env("AWS_CLI_AUTO_PROMPT", "off")
            .env_remove("XT_CONFIG")
            .env_remove("XT_STATE_DIR")
            .env_remove("XT_KEY");
        let out = crate::proc::output_limited(
            &mut cmd,
            None,
            Some(Instant::now() + Duration::from_secs(15)),
            true,
            8 * 1024 * 1024,
        )?;
        ensure!(out.status.success(), "inventory failed");
        self.items(&serde_json::from_slice(&out.stdout)?)
    }

    fn items(&self, root: &Value) -> Result<Vec<Value>> {
        let machines = rows(root, &self.collection, true)?;
        if let Some(total) = self.total {
            ensure!(root.pointer(total).and_then(Value::as_u64) == Some(machines.len() as u64), "incomplete inventory");
        }
        let mut selected = BTreeMap::new();
        for m in machines {
            if self.running.is_empty()
                || !self
                    .running
                    .iter()
                    .all(|(path, expected)| m.pointer(path).and_then(Value::as_str) == Some(*expected))
            {
                continue;
            }
            let id = match &m[self.id] {
                Value::String(s) if self.id_suffix => {
                    let Some((_, id)) = s.rsplit_once('/').filter(|(_, id)| identifier(id)) else { continue };
                    id.to_owned()
                }
                Value::String(s) if identifier(s) => s.clone(),
                Value::Number(n) if !self.id_suffix && n.is_u64() => n.to_string(),
                _ => continue,
            };
            let label = &m[self.name];
            let name = match self.name_tag {
                None => label.as_str(),
                Some([key, expected, value]) => label
                    .as_array()
                    .and_then(|tags| tags.iter().find(|tag| tag[key] == expected))
                    .and_then(|tag| tag[value].as_str()),
            }
            .filter(|s| identifier(s) && *s != id);
            let mut addresses = Vec::new();
            for network in rows(m, &self.networks, false)? {
                if self.network_filter.is_some_and(|[key, value]| network[key] != value) {
                    continue;
                }
                let Some(field) = network.pointer(self.address).and_then(Value::as_str) else { continue };
                if self.comma_separated {
                    addresses.extend(field.split(',').filter_map(|s| address(s.trim())));
                } else {
                    addresses.extend(address(field));
                }
            }
            for ip in addresses {
                let title = name.map_or_else(|| id.clone(), |name| format!("{name} · {id}"));
                let item = json!({"label":format!("{title} · {ip}"),"instance":id,"fields":{"host":ip}});
                ensure!(selected.insert(ip, item).is_none(), "ambiguous host address");
                ensure!(selected.len() <= 2000, "inventory too large");
            }
        }
        let mut results: Vec<Value> = selected.into_values().collect();
        results.sort_by(|a, b| a["label"].as_str().cmp(&b["label"].as_str()));
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_profiles_have_complete_bindings_and_static_commands() {
        let services = super::super::connections::catalog();
        for (id, profile) in PROFILES.iter() {
            assert!(identifier(id));
            assert!(
                services.iter().any(|s| s.kind == "ssh" && s.cloud.is_some_and(|c| std::ptr::eq(c.0, profile))),
                "{id}"
            );
            assert!(profile.argv.len() >= 2 && identifier(profile.argv[0]));
            assert!(
                profile
                    .argv
                    .iter()
                    .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_=,.".contains(&b)))
            );
            assert!(!profile.running.is_empty() && !profile.collection.is_empty());
            assert!(!profile.id.is_empty() && !profile.name.is_empty() && !profile.unavailable.is_empty());
            assert!(profile.running.iter().all(|(p, v)| p.starts_with('/') && !v.is_empty()));
            assert!(
                profile
                    .collection
                    .iter()
                    .chain(&profile.networks)
                    .chain([&profile.address])
                    .all(|path| path.is_empty() || path.starts_with('/'))
            );
            assert!(profile.network_filter.is_none() || !profile.networks.is_empty());
            assert!(profile.total.is_none_or(|path| path.starts_with('/')));
        }
        for invalid in [json!("missing"), json!({"argv":["program"]}), json!("aws --version")] {
            assert!(serde_json::from_value::<Cloud>(invalid).is_err());
        }
    }

    #[test]
    fn a_partial_inventory_cannot_confirm_ownership_of_an_address() {
        let profile = &PROFILES["vultr"];
        let mut response =
            json!({"instances":[{"id":"id-7","status":"active","power_status":"running","main_ip":"203.0.113.7"}]});
        assert!(profile.items(&response).is_err());
        for total in [json!(2), json!(0), json!("1"), Value::Null] {
            response["meta"]["total"] = total;
            assert!(profile.items(&response).is_err());
        }
        response["meta"]["total"] = json!(1);
        assert_eq!(profile.items(&response).unwrap().len(), 1);
    }
}
