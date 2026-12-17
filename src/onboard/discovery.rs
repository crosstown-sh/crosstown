//! The member chooses when to discover. Neither the browser nor a catalogue
//! entry can supply a URL, command, credential or arbitrary response mapping.
use super::{
    Hint,
    connections::{GITHUB_CLI, Inventory, branch, catalog, repository},
};
use crate::{credential::Source, http::Api};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Args, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Discover {
    /// Service ID, e.g. github, tesser or ssh
    service: String,
    /// Existing sign-in method declared by the service
    #[arg(long)]
    auth: Option<String>,
    /// Read the platform of one listed SSH destination with uname -sm
    #[arg(long, value_name = "HOST")]
    inspect: Option<String>,
    /// Use the installed provider CLI instead of the default SSH inventory
    #[arg(long, value_parser = ["provider"])]
    source: Option<String>,
    /// Recheck this provider instance ID before platform detection
    #[arg(long, value_name = "ID")]
    instance: Option<String>,
    /// One page at a time. Defaults to 1.
    #[arg(long)]
    page: Option<u32>,
    /// List every machine with tailscale or ssh, and check the eligible ones over SSH
    #[arg(long, conflicts_with_all = ["auth", "inspect", "source", "instance", "page"])]
    #[serde(skip)]
    all: bool,
    /// With --all: add these devices, by device name or host, as reviewed targets
    #[arg(long, requires = "all", num_args = 1.., value_name = "DEVICE")]
    #[serde(skip)]
    add: Vec<String>,
    /// With --add: save the targets. Without it, only preview them
    #[arg(long, requires = "add")]
    #[serde(skip)]
    apply: bool,
    /// With --add: put the new targets in automatic placement
    #[arg(long, requires = "add")]
    #[serde(skip)]
    auto: bool,
    /// With --all: one checkout directory for every machine, in place of one under each login's home
    #[arg(long, requires = "all", value_name = "DIR")]
    #[serde(skip)]
    work_dir: Option<String>,
    /// With --all: include devices shared in from another tailnet
    #[arg(long, requires = "all")]
    #[serde(skip)]
    include_shared: bool,
    /// With --all: preselect devices with this ACL tag [default: tag:crosstown]
    #[arg(long, requires = "all", value_name = "TAG")]
    #[serde(skip)]
    select_tag: Option<String>,
    #[arg(long)]
    #[serde(skip)]
    json: bool,
}

fn repositories(api: &Api, page: u32) -> Result<Value> {
    let data =
        api.get(&format!("/user/repos?visibility=private&sort=full_name&direction=asc&per_page=100&page={page}"))?;
    let rows = data.as_array().context("invalid repository list")?;
    ensure!(rows.len() <= 100, "unexpected page size");
    let mut items = vec![];
    for row in rows {
        // Never return URLs, metadata, permissions, or provider error bodies.
        if row["private"] != true
            || row["archived"] == true
            || row["disabled"] == true
            || row.pointer("/permissions/push") == Some(&Value::Bool(false))
        {
            continue;
        }
        let Some(repo) = row["full_name"].as_str().filter(|s| repository(s)) else { continue };
        let Some(branch) = row["default_branch"].as_str().filter(|s| branch(s)) else { continue };
        items.push(json!({"label":repo,"fields":{"repo":repo,"branch":branch}}));
    }
    let next = (rows.len() == 100).then_some(page + 1);
    Ok(json!({"version":1,"items":items,"next":next}))
}

pub(super) fn inspect_host(mut item: Value, host: &str) -> Result<Value> {
    let (platform, worker) = crate::kind::ssh::discover_platform(host).map_err(|_| {
        Hint("Could not detect a supported platform. Check SSH access, the trusted host key and uname -sm.")
    })?;
    item["fields"]["platform"] = json!(platform);
    item["worker"] = json!(worker);
    Ok(json!({"version":1,"items":[item],"next":null}))
}

fn inspect_pinned(mut item: Value, host: &str, pins: &[String]) -> Result<Value> {
    let survey = crate::kind::ssh::survey(host, pins, super::finder::CHECK_LIMIT);
    match survey.status {
        "reachable" => {
            item["fields"]["platform"] = json!(survey.platform);
            item["worker"] = json!(survey.worker);
            Ok(json!({"version":1,"items":[item],"next":null}))
        }
        "host_key_mismatch" => bail!(Hint(
            "The machine presented an SSH host key its tailnet did not publish. Crosstown refused to connect."
        )),
        _ => {
            bail!(Hint("Could not detect a supported platform. Check SSH access, the trusted host key and uname -sm."))
        }
    }
}

impl Discover {
    fn query(&self, only: Option<Vec<String>>) -> Result<super::finder::Query> {
        let service = catalog().iter().find(|s| s.id == self.service).context(Hint("Unknown connection service."))?;
        ensure!(service.kind == "ssh" && service.cloud.is_none(), Hint("Use --all with tailscale or ssh."));
        Ok(super::finder::Query {
            from: service.inventory,
            check: true,
            include_shared: self.include_shared,
            select_tag: self.select_tag.clone(),
            only,
            work_dir: self.work_dir.clone(),
        })
    }

    pub(crate) fn read(&self) -> Result<Value> {
        ensure!(!crate::identity::agent::present(), Hint("Only a member may discover destinations."));
        if self.all {
            return super::finder::find(&self.query(None)?);
        }
        let service = catalog().iter().find(|s| s.id == self.service).context(Hint("Unknown connection service."))?;
        let page = self.page.unwrap_or(1);
        ensure!((1..=10000).contains(&page), Hint("Choose a valid page number."));
        if let Some(source) = &self.source {
            ensure!(
                source == "provider" && page == 1 && self.auth.is_none(),
                Hint("Use the active provider CLI profile without a page number or credential method.")
            );
            let cloud = service.cloud.context(Hint("This service has no provider inventory."))?;
            return cloud.read(self.inspect.as_deref(), self.instance.as_deref());
        }
        ensure!(self.instance.is_none(), Hint("Instance IDs require provider inventory."));
        match service.kind.as_str() {
            "ssh" => {
                ensure!(page == 1 && self.auth.is_none(), Hint("SSH discovery takes no page or credentials."));
                let found = match service.inventory {
                    Inventory::Aliases => {
                        super::discover(false, None).map_err(|_| Hint("Could not read the local SSH aliases."))?
                    }
                    Inventory::Tailnet => super::discover(true, None)
                        .map_err(|_| Hint("Could not read the tailnet. Check tailscale status and try again."))?,
                };
                if let Some(host) = &self.inspect {
                    ensure!(super::safe_host(host), Hint("Choose a listed SSH host."));
                    let (name, _) = found
                        .candidates
                        .iter()
                        .find(|(_, h)| *h == host)
                        .context(Hint("Host no longer listed. Choose a destination again."))?;
                    let item = json!({"label":name,"fields":{"host":host}});
                    // A device that publishes its SSH host keys is checked against them alone.
                    let pins = match service.inventory {
                        Inventory::Tailnet => super::tailnet::read(true)
                            .ok()
                            .and_then(|list| list.into_iter().find(|d| d.host == *host))
                            .map(|d| d.host_keys)
                            .unwrap_or_default(),
                        Inventory::Aliases => vec![],
                    };
                    if !pins.is_empty() {
                        return inspect_pinned(item, host, &pins);
                    }
                    return inspect_host(item, host);
                }
                let items = found
                    .candidates
                    .into_iter()
                    .map(|(name, host)| json!({"label":name,"fields":{"host":host}}))
                    .collect::<Vec<_>>();
                Ok(json!({"version":1,"items":items,"next":null}))
            }
            "github" => {
                ensure!(self.inspect.is_none(), Hint("Platform detection requires an SSH service."));
                let command = match self.auth.as_deref() {
                    Some("github-cli") => Some(GITHUB_CLI),
                    Some("environment") => None,
                    _ => bail!(Hint("Choose GitHub CLI or GITHUB_TOKEN to find repositories.")),
                };
                let deadline = Instant::now() + Duration::from_secs(15);
                let token =
                    Source { login: None, command, var: "GITHUB_TOKEN".into() }.fetch_before(Some(deadline)).map_err(
                        |_| Hint("Sign in with gh auth login or supply GITHUB_TOKEN to the terminal running xt."),
                    )?;
                let api = Api::github_bearer("https://api.github.com", crate::credential::Bearer::fixed(token.value));
                api.set_deadline(Some(deadline));
                repositories(&api, page)
                    .map_err(|_| Hint("Could not list private repositories. Check GitHub access and try again.").into())
            }
            _ => bail!(Hint("This route uses manual destination entry.")),
        }
    }
    /// Check only the chosen devices, then preview or save their suggested
    /// targets through the same writer as `xt add`.
    fn add(&self) -> Result<i32> {
        ensure!(!crate::identity::agent::present(), Hint("Only a member may discover destinations."));
        let query = self.query(Some(self.add.clone()))?;
        let found = super::finder::find(&query)?;
        let mut picks = Vec::new();
        for wanted in &self.add {
            let m = found["machines"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| {
                    [&m["device"], &m["host"]]
                        .iter()
                        .any(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(wanted)))
                })
                .with_context(|| format!("{wanted} is not listed. Run xt discover {} --all", self.service))?;
            if let Some(target) = m["configured"].as_str() {
                bail!("{wanted} is already the target {target}");
            }
            if let Some(reason) = m["skip"].as_str() {
                bail!("{wanted} is skipped: {}", reason.replace('_', " "));
            }
            let check = &m["check"];
            let status = check["status"].as_str().unwrap_or("unchecked");
            ensure!(status == "reachable", "{wanted} is {}. {}", status.replace('_', " "), advice(status));
            let suggested = &m["suggested"];
            let work_dir = suggested["work_dir"]
                .as_str()
                .with_context(|| format!("{wanted} reported no home directory. Use --work-dir"))?;
            let tags = suggested["tags"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned);
            picks.push(super::finder::Pick {
                host: m["host"].as_str().context("missing host")?.to_owned(),
                name: suggested["name"].as_str().context("missing name")?.to_owned(),
                platform: check["platform"].as_str().context("missing platform")?.to_owned(),
                work_dir: work_dir.to_owned(),
                slots: suggested["slots"].as_u64().and_then(|n| u32::try_from(n).ok()),
                tags: tags.collect(),
            });
        }
        let change = super::finder::change(query.from, self.include_shared, picks)?;
        let opts = super::Options { slots: None, tags: vec![], auto: self.auto, dry_run: !self.apply, json: self.json };
        let code = super::publish(change, &opts, false)?;
        if !self.apply && !self.json {
            println!("Nothing was saved. Repeat with --apply to add these targets.");
        }
        Ok(code)
    }

    pub fn run(self) -> Result<i32> {
        if !self.add.is_empty() {
            return self.add();
        }
        let result = self.read()?;
        if self.all && !self.json {
            print_machines(&result, &self.service);
            return Ok(0);
        }
        if self.json {
            println!("{result}");
        } else {
            for item in result["items"].as_array().unwrap() {
                let label = item["label"].as_str().unwrap();
                let fields = &item["fields"];
                if let Some(platform) = fields["platform"].as_str() {
                    println!(
                        "{}  {platform}  local xtd {}",
                        fields["host"].as_str().unwrap(),
                        item["worker"].as_str().unwrap()
                    );
                } else if item["instance"].is_string() {
                    println!("{label}");
                } else if let Some(host) = fields["host"].as_str().filter(|s| *s != label) {
                    println!("{label}  {host}");
                } else {
                    println!("{label}  {}", fields["branch"].as_str().unwrap_or(""));
                }
            }
            if let Some(next) = result["next"].as_u64() {
                println!("For more, repeat with --page {next}");
            }
        }
        Ok(0)
    }
}

/// What to do about a check that did not reach the machine.
pub(crate) fn advice(status: &str) -> &'static str {
    match status {
        "timed_out" => "Check that it is awake. Tailscale SSH check mode needs one ssh login from a terminal first.",
        "unreachable" => "Check that it is on and that ssh reaches it from a terminal.",
        "auth_refused" => "Check your SSH user and key, or turn on Tailscale SSH for this device.",
        "host_key_unknown" => "Connect once with ssh from a terminal and check the host key.",
        "host_key_changed" => "The host key differs from known_hosts. Find out why before trusting it.",
        "host_key_mismatch" => {
            "The machine presented a host key its tailnet did not publish. Crosstown refused it. Find out why."
        }
        "unsupported" => "Crosstown runs on 64-bit Linux and macOS, on arm64 and x64.",
        _ => "",
    }
}

fn print_machines(result: &Value, service: &str) {
    let machines = result["machines"].as_array().map(Vec::as_slice).unwrap_or_default();
    let place = if result["source"] == "tailnet" { "on your tailnet" } else { "in ~/.ssh/config" };
    let found = result["found"].as_u64().unwrap_or_default();
    println!(
        "Found {found} {} {place}, {} new.",
        if found == 1 { "machine" } else { "machines" },
        result["new"].as_u64().unwrap_or_default()
    );
    let mut chosen = vec![];
    for m in machines {
        let device = m["device"].as_str().unwrap_or_default();
        let check = &m["check"];
        let suggested = &m["suggested"];
        let mut facts: Vec<String> = vec![];
        if let Some(target) = m["configured"].as_str() {
            println!("  ✓ {device}  added as {target}");
            continue;
        }
        if let Some(reason) = m["skip"].as_str() {
            let os = m["os"].as_str().filter(|_| reason == "unsupported_os").map(|os| format!(" ({os})"));
            println!("  - {device}  skipped: {}{}", reason.replace('_', " "), os.unwrap_or_default());
            continue;
        }
        if let Some(platform) = check["platform"].as_str() {
            facts.push(platform.to_owned());
        }
        if let Some(n) = check["cpus"].as_u64() {
            facts.push(format!("{n} cores"));
        }
        if let Some(bytes) = check["memory_bytes"].as_u64() {
            facts.push(format!("{:.0} GiB", bytes as f64 / 1073741824.0));
        }
        if m["tailscale_ssh"] == true {
            facts.push("Tailscale SSH".into());
        }
        let status = check["status"].as_str().unwrap_or("unchecked");
        let mark = if suggested["selected"] == true { "[x]" } else { "[ ]" };
        println!("  {mark} {device}  {}  {}", m["host"].as_str().unwrap_or_default(), status.replace('_', " "));
        if status == "reachable" {
            if check["worker"] != "available" {
                facts.push(format!("local xtd {}", check["worker"].as_str().unwrap_or("missing")));
            }
            println!("      {}", facts.join(" · "));
            let tags = suggested["tags"].as_array().map(Vec::as_slice).unwrap_or_default();
            println!(
                "      as {} · {} slots{}",
                suggested["name"].as_str().unwrap_or_default(),
                suggested["slots"].as_u64().unwrap_or(1),
                if tags.is_empty() {
                    String::new()
                } else {
                    format!(" · tags {}", tags.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                }
            );
            if suggested["selected"] == true {
                chosen.push(device);
            }
        } else if !advice(status).is_empty() {
            println!("      {}", advice(status));
        }
    }
    if !chosen.is_empty() {
        println!("Preview the selected machines with xt discover {service} --all --add {}", chosen.join(" "));
    } else if found > 0 {
        println!("Choose machines with xt discover {service} --all --add DEVICE...");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    #[test]
    fn private_destinations_are_paged_filtered_and_redacted() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Api::github(&format!("http://{}", listener.local_addr().unwrap()), "test-token");
        let server = std::thread::spawn(move || {
            let mut page = vec![
                json!({"private":true,"full_name":"team/runs","default_branch":"team/release","other":"sentinel"}),
            ];
            for (key, value) in [
                ("private", json!(false)),
                ("archived", json!(true)),
                ("disabled", json!(true)),
                ("permissions", json!({"push":false})),
                ("full_name", json!("team/x/other")),
                ("default_branch", json!("x?ref=other")),
            ] {
                let mut row = page[0].clone();
                row[key] = value;
                page.push(row);
            }
            page.resize(100, json!({}));
            for (n, body) in [(1, json!(page).to_string()), (2, "[]".into())] {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = vec![];
                while !req.ends_with(b"\r\n\r\n") {
                    let mut b = [0];
                    s.read_exact(&mut b).unwrap();
                    req.push(b[0]);
                }
                let text = String::from_utf8(req).unwrap();
                assert!(text.starts_with(&format!(
                    "GET /user/repos?visibility=private&sort=full_name&direction=asc&per_page=100&page={n} "
                )));
                assert!(text.contains("test-token"));
                write!(s,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        });
        let first = repositories(&api, 1).unwrap();
        assert_eq!(
            first,
            json!({"version":1,"next":2,"items":[{"label":"team/runs","fields":{"repo":"team/runs","branch":"team/release"}}]})
        );
        assert_eq!(repositories(&api, 2).unwrap(), json!({"version":1,"next":null,"items":[]}));
        server.join().unwrap();
    }
}
