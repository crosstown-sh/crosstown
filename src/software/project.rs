use super::{COMMANDS, Inventory, small_file};
use crate::{admission::Demand, snapshot::Repo};
use anyhow::{Context, Result, bail, ensure};
use std::{collections::BTreeMap, path::Path, time::Instant};

pub(crate) type Pins = BTreeMap<String, String>;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Requirements {
    pub tools: Pins,
    pub labels: Vec<crate::tags::Selector>,
}

impl Requirements {
    pub(crate) fn requires_catalogue(&self) -> bool {
        self.tools.keys().any(|name| super::managed::custom_name(name))
    }
}

const FILES: &[&str] = &[
    ".tool-versions",
    "mise.toml",
    ".mise.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
    "devcontainer.json",
    ".devcontainer/devcontainer.json",
];

const VERSION_FILES: &[(&str, &str)] = &[
    (".node-version", "node"),
    (".nvmrc", "node"),
    (".python-version", "python"),
    (".xcode-version", "xcode"),
    (".go-version", "go"),
    (".ruby-version", "ruby"),
    (".java-version", "java"),
    (".swift-version", "swift"),
    (".bun-version", "bun"),
    (".deno-version", "deno"),
    (".zig-version", "zig"),
];

fn manifests() -> impl Iterator<Item = &'static str> {
    FILES.iter().copied().chain(VERSION_FILES.iter().map(|&(file, _)| file))
}

fn version_file(name: &str) -> Option<&'static str> {
    VERSION_FILES.iter().find(|&&(file, _)| file == name).map(|&(_, tool)| tool)
}

fn tool_name(name: &str) -> Option<&str> {
    canonical(name).or_else(|| super::managed::custom_name(name).then_some(name))
}

fn canonical(name: &str) -> Option<&'static str> {
    let name = match name {
        "nodejs" => "node",
        "rustc" => "rust",
        "python3" => "python",
        "golang" => "go",
        "dotnet-core" => "dotnet",
        other => other,
    };
    COMMANDS.iter().find(|(n, _, _)| *n == name).map(|e| e.0)
}

/// A measured requirement pins every bound on the same software to
/// one observed value, even if a provider also publishes a version.
pub(crate) fn measured(needs: &[String], key: &str) -> bool {
    needs
        .iter()
        .filter_map(|s| s.strip_prefix("tool:"))
        .any(|tool| tool.split('@').next().and_then(tool_name) == Some(key))
}

fn command_tool(word: &str) -> Option<&'static str> {
    match word {
        "cargo" => Some("rust"),
        "yarn" | "pnpm" | "npm" | "npx" => "node".into(),
        "xcodebuild" => "xcode".into(),
        "pytest" | "pip" | "pip3" => "python".into(),
        _ => canonical(word),
    }
}

pub(super) fn matches_pin(actual: &str, pin: &str) -> bool {
    if actual == pin {
        return true;
    }
    match pin {
        "*" => true,
        "stable" => actual.as_bytes().first().is_some_and(u8::is_ascii_digit) && !actual.contains('-'),
        "nightly" | "beta" => actual.split_once('-').is_some_and(|(_, channel)| channel == pin),
        _ => actual.strip_prefix(pin).is_some_and(|v| v.starts_with('.') && !v.contains('-')),
    }
}

pub(crate) fn mismatch(required: &Requirements, inventory: &Inventory) -> Option<String> {
    let tags = inventory.tags();
    for label in &required.labels {
        // A full or merged report can contain tools requested by another
        // job. A plain custom label must never depend on that cache history.
        if super::managed::custom_name(&label.name) && !required.tools.contains_key(&label.name) {
            return Some(format!("needs {label}, missing tag or project tool pin"));
        }
        if !label.satisfied(&required.labels, &tags) {
            let offered = tags
                .iter()
                .filter(|v| v.split_once('=').is_some_and(|(name, _)| name == label.name))
                .cloned()
                .collect::<Vec<_>>();
            return Some(if offered.is_empty() {
                format!("needs {label}, no matching capability reported")
            } else {
                format!("needs {label}, reported {}", offered.join(", "))
            });
        }
    }
    for (tool, pin) in &required.tools {
        match inventory.tools.get(tool) {
            None if inventory.unverified.contains(tool) => {
                return Some(format!("needs {tool}@{pin}, version check did not succeed"));
            }
            None => return Some(format!("needs {tool}@{pin}, no active version detected")),
            Some(v) if !matches_pin(v, pin) => return Some(format!("needs {tool}@{pin}, found {tool}@{v}")),
            _ => (),
        }
    }
    None
}

fn add(tools: &mut Pins, name: &str, value: &str) -> Result<()> {
    let name = tool_name(name).context("unsupported tool name")?;
    let pin = value.trim().strip_prefix('v').unwrap_or(value.trim());
    let pin = pin.strip_suffix(".x").unwrap_or(pin);
    ensure!(
        pin.len() <= 48
            && (pin == "*"
                || (name == "rust" && matches!(pin, "stable" | "nightly" | "beta"))
                || pin.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))),
        "unsupported {name} version, use a numeric version or prefix"
    );
    if let Some(old) = tools.get(name) {
        if matches_pin(old, pin) {
            return Ok(());
        }
        ensure!(matches_pin(pin, old), "conflicting versions for {name}");
    }
    tools.insert(name.into(), pin.into());
    Ok(())
}

pub(crate) struct Selection {
    explicit: Pins,
    all: bool,
    inferred: Option<String>,
}

impl Selection {
    pub fn without_source(&self) -> Result<Pins> {
        ensure!(!self.all, "--need project-tools requires a source tree");
        Ok(self.explicit.clone())
    }

    pub fn new(needs: &[String], command: &[String]) -> Result<Self> {
        let mut explicit = Pins::new();
        for s in needs.iter().filter_map(|n| n.strip_prefix("tool:")) {
            let (name, v) = s.split_once('@').unwrap_or((s, "*"));
            add(&mut explicit, name, v).context("use --need tool:NAME or tool:NAME@VERSION")?;
        }
        // Unknown commands do not opt a project into manifest processing.
        let inferred = crate::classify::explicit_tool(command).and_then(|word| {
            command_tool(word).map(str::to_owned).or_else(|| explicit.contains_key(word).then(|| word.to_owned()))
        });
        Ok(Self { explicit, all: needs.iter().any(|s| s == "project-tools"), inferred })
    }

    fn reads(&self, name: &str) -> bool {
        self.all
            || match name {
                "rust-toolchain" | "rust-toolchain.toml" => self.inferred.as_deref() == Some("rust"),
                "devcontainer.json" | ".devcontainer/devcontainer.json" => false,
                _ => self.inferred.as_deref().is_some_and(|tool| version_file(name).is_none_or(|v| v == tool)),
            }
    }

    fn parse(&self, files: BTreeMap<String, String>) -> Result<Pins> {
        let mut tools = self.explicit.clone();
        let mut found = false;
        for (file, contents) in files {
            let mut include = |name: &str, pin: &str| -> Result<()> {
                if !self.all && (self.inferred.is_none() || tool_name(name) != self.inferred.as_deref()) {
                    return Ok(());
                }
                found = true;
                add(&mut tools, name, pin).with_context(|| format!("invalid tool requirement in {file}"))
            };
            match file.as_str() {
                ".tool-versions" => {
                    for line in contents.lines() {
                        let fields: Vec<_> = line.split('#').next().unwrap_or("").split_whitespace().collect();
                        if let Some(&name) = fields.first() {
                            include(name, if fields.len() == 2 { fields[1] } else { "" })?;
                        }
                    }
                }
                "mise.toml" | ".mise.toml" => {
                    let doc = contents.parse::<toml::Table>().ok().context("invalid mise configuration")?;
                    if let Some(table) = doc.get("tools").and_then(|v| v.as_table()) {
                        for (name, v) in table {
                            include(name, v.as_str().or_else(|| v.get("version")?.as_str()).unwrap_or(""))?;
                        }
                    }
                }
                "rust-toolchain" if !contents.trim_start().starts_with('[') => include("rust", &contents)?,
                "rust-toolchain" | "rust-toolchain.toml" if self.all || self.inferred.as_deref() == Some("rust") => {
                    let doc = contents.parse::<toml::Table>().ok().context("invalid Rust toolchain manifest")?;
                    include(
                        "rust",
                        doc.get("toolchain").and_then(|v| v.get("channel")).and_then(|v| v.as_str()).unwrap_or(""),
                    )?;
                }
                "devcontainer.json" | ".devcontainer/devcontainer.json" if self.all => {
                    let doc = serde_json::from_str::<serde_json::Value>(&contents)
                        .ok()
                        .context("expected a JSON devcontainer manifest")?;
                    if let Some(features) = doc["features"].as_object() {
                        for (name, options) in features {
                            if let Some(pin) = options["version"].as_str() {
                                let name = name.rsplit('/').next().unwrap_or("").split(':').next().unwrap_or("");
                                include(name, pin)?;
                            }
                        }
                    }
                }
                _ => {
                    if let Some(tool) = version_file(&file) {
                        include(tool, &contents)?;
                    }
                }
            }
        }
        ensure!(!self.all || found, "project-tools needs at least one project tool version");
        Ok(tools)
    }

    pub fn local(&self, root: &Path) -> Result<Pins> {
        if !self.all && self.inferred.is_none() {
            return Ok(self.explicit.clone());
        }
        let mut files = BTreeMap::new();
        for name in manifests() {
            let path = root.join(name);
            if !self.reads(name) {
                continue;
            }
            if !path.try_exists()? {
                continue;
            }
            ensure!(
                !name.contains('/') || !root.join(".devcontainer").is_symlink(),
                "refusing linked manifest directory"
            );
            let text = small_file(&path).with_context(|| format!("cannot read regular {name} up to 64 KiB"))?;
            files.insert(name.to_owned(), text);
        }
        self.parse(files)
    }

    pub fn snapshot(&self, repo: &Repo, commit: &str) -> Result<Pins> {
        if !self.all && self.inferred.is_none() {
            return Ok(self.explicit.clone());
        }
        let mut files = BTreeMap::new();
        let mut args = vec!["ls-tree", "-l", commit, "--"];
        args.extend_from_slice(FILES);
        for &(name, _) in VERSION_FILES {
            args.push(name);
        }
        for entry in repo.git(args, &[])?.lines() {
            let (fields, name) = entry.split_once('\t').context("invalid manifest entry")?;
            if !manifests().any(|m| m == name) || !self.reads(name) {
                continue;
            }
            let parts: Vec<_> = fields.split_whitespace().collect();
            let [mode, "blob", oid, size] = parts.as_slice() else { bail!("invalid manifest {name}") };
            ensure!(
                matches!(*mode, "100644" | "100755") && size.parse::<usize>()? <= 65536,
                "invalid or oversized {name}"
            );
            files.insert(name.into(), repo.git(["cat-file", "blob", oid], &[])?);
        }
        self.parse(files)
    }
}

impl Demand {
    pub fn require_tools(
        &mut self,
        target: &str,
        tools: Pins,
        labels: Vec<crate::tags::Selector>,
        local: bool,
        deadline: Option<Instant>,
    ) -> Result<()> {
        if tools.is_empty() && labels.is_empty() {
            return Ok(());
        }
        ensure!(tools.len() <= super::MAX_TOOLS, "too many requested tools");
        let mut labels = labels;
        // A project pin can turn an ordinary, already matched tag into
        // a measurement. Apply its bounds to that same installed version.
        for raw in &self.selectors {
            if let Some(s) = crate::tags::Selector::parse(raw)
                && tools.contains_key(&s.name)
                && !labels.contains(&s)
            {
                labels.push(s);
            }
        }
        let needs = Requirements { tools, labels };
        if local {
            let mut names = super::probe_names(&needs);
            if let Some(previous) = &self.local_software {
                if previous.covers(&needs) {
                    self.software.insert(target.into(), needs);
                    return Ok(());
                }
                names.extend(previous.requested.iter().cloned());
                names.sort();
                names.dedup();
            }
            self.local_software = Some(super::discover(None, Some(names), deadline)?);
        }
        self.software.insert(target.into(), needs);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn measured_tags_and_configured_labels_share_the_same_matching_rules() {
        let mut needs = Requirements::default();
        for s in ["xcode>=16.2", "simulator.ios=18"] {
            needs.labels.push(crate::tags::Selector::parse(s).unwrap());
        }
        let mut inv = Inventory {
            tools: BTreeMap::from([("xcode".into(), "16.10".into())]),
            simulator_runtimes: vec!["ios-18.2".into()],
            ..Default::default()
        };
        assert!(mismatch(&needs, &inv).is_none());
        inv.xcode_versions.push("16.10".into());
        inv.tools.insert("xcode".into(), "16.1".into());
        assert!(mismatch(&needs, &inv).unwrap().contains("xcode=16.1"));
        inv.tools.insert("xcode".into(), "16.10".into());
        inv.simulator_runtimes = vec!["watchos-18".into(), "ios-180".into()];
        assert!(mismatch(&needs, &inv).unwrap().contains("simulator.ios=18"));
    }

    #[test]
    fn unrelated_cached_measurement_cannot_authorise_an_unpinned_custom_label() {
        let mut needs = Requirements {
            tools: BTreeMap::from([("node".into(), "22".into())]),
            labels: vec![crate::tags::Selector::parse("acme-build>=3").unwrap()],
        };
        let inv = Inventory {
            tools: BTreeMap::from([("node".into(), "22.1".into()), ("acme-build".into(), "3.4".into())]),
            ..Default::default()
        };
        assert!(mismatch(&needs, &inv).is_some());
        needs.tools.insert("acme-build".into(), "3".into());
        assert!(mismatch(&needs, &inv).is_none());
    }

    #[test]
    fn simple_version_files_only_apply_to_their_own_command() {
        for &(file, tool) in VERSION_FILES {
            let files = BTreeMap::from([(file.into(), "v2.13.x\n".to_owned())]);
            let cmd = Selection::new(&[], &[tool.into()]).unwrap();
            assert!(cmd.reads(file));
            assert_eq!(cmd.parse(files).unwrap()[tool], "2.13");
            assert!(!Selection::new(&[], &["git".into()]).unwrap().reads(file));
        }
    }

    #[test]
    fn prefix_is_component_bounded() {
        assert!(matches_pin("20.11.1", "20"));
        assert!(!matches_pin("2.10.1", "2.1"));
        assert!(!matches_pin("1.82.1-nightly", "1.82"));
        assert!(matches_pin("1.82.1-nightly", "nightly"));
        assert!(Selection::new(&["tool:node@latest;echo".into()], &[]).is_err());
        assert!(Selection::new(&["tool:../bin".into()], &[]).is_err());
    }

    #[test]
    fn project_versions_are_data_only_and_intersect_with_explicit_constraints() {
        let files = BTreeMap::from([
            ("mise.toml".into(), "[tools]\nnode='22.4'\npython={version='3.12'}".into()),
            (".tool-versions".into(), "nodejs 22 # release\nruby 3.2".into()),
            ("rust-toolchain.toml".into(), "[toolchain]\nchannel='stable'".into()),
            (".xcode-version".into(), "16.1\n".into()),
            (
                ".devcontainer/devcontainer.json".into(),
                r#"{"features":{"ghcr.io/devcontainers/features/go:1":{"version":"1.24.1"}}}"#.into(),
            ),
        ]);
        let all = Selection::new(&["project-tools".into(), "tool:node@22".into()], &[])
            .unwrap()
            .parse(files.clone())
            .unwrap();
        assert_eq!(all.len(), 6);
        assert_eq!(all["go"], "1.24.1");
        assert_eq!(all["node"], "22.4");
        let cmd = ["cargo test".into()];
        assert_eq!(
            Selection::new(&[], &cmd).unwrap().parse(files.clone()).unwrap(),
            BTreeMap::from([("rust".into(), "stable".into())])
        );
        assert!(Selection::new(&["tool:rust@nightly".into()], &cmd).unwrap().parse(files).is_err());
    }
}
