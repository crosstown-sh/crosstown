//! Native toolchains visible to the host, before any target setup.
//! Requests select built-in or owner-approved probes. Neither a manifest nor a ticket
//! supplies a program, a path, a shell fragment or a version command.
pub mod managed;
mod project;
use crate::{proc, shims, time};
use anyhow::Result;
pub(crate) use project::{Requirements, Selection, measured, mismatch};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Inventory {
    /// Empty for a full inventory. A partial reading only establishes
    /// absence for the named tools, never for other waiting clients.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified: Vec<String>,
    /// Owner-approved packages, separate from measured executable versions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available: Vec<managed::Offer>,
    pub sampled_at: u64,
    pub os_version: Option<String>,
    pub tools: BTreeMap<String, String>,
    pub xcode_versions: Vec<String>,
    pub simulator_runtimes: Vec<String>,
    #[serde(default)]
    pub gpus: Vec<Gpu>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Gpu {
    pub model: String,
    pub driver: Option<String>,
    pub driver_version: Option<String>,
}

fn linux_gpus(root: &Path) -> Vec<Gpu> {
    let mut cards = Vec::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(index) = name.to_str().and_then(|s| s.strip_prefix("card")) else { continue };
        if index.parse::<u32>().is_err() {
            continue;
        }
        let device = entry.path().join("device");
        let value = |name: &str| {
            small_file(&device.join(name)).map(|s| s.trim().to_owned()).filter(|v| !v.is_empty() && v.len() < 128)
        };
        let Some(vendor) = value("vendor") else { continue };
        let Some(id) = value("device") else { continue };
        let driver = fs::read_link(device.join("driver")).ok().and_then(|p| Some(p.file_name()?.to_str()?.to_owned()));
        let model = value("product_name").unwrap_or_else(|| format!("{vendor}:{id}"));
        cards.push(Gpu { model, driver, driver_version: value("driver/module/version") });
    }
    cards.sort_by(|a, b| a.model.cmp(&b.model));
    cards
}

/// Map reported names to the fixed probes that can supply them.
/// Selection and routing have no platform or tool-specific branches.
pub(crate) fn detector(key: &str) -> Option<&'static str> {
    if key.starts_with("simulator.") {
        return Some("simulators");
    }
    COMMANDS.iter().find(|(name, _, _)| *name == key).map(|c| c.0)
}

pub(crate) fn probe_names(required: &Requirements) -> Vec<String> {
    let mut names: Vec<_> = required
        .tools
        .keys()
        .cloned()
        .chain(required.labels.iter().filter_map(|s| detector(&s.name).map(str::to_owned)))
        .collect();
    names.sort();
    names.dedup();
    names
}

// The Xcode shim reached by xcrun can run first-launch installation even
// for "list". Query the installed CoreSimulator binary directly or abstain.
const RUNTIME_LISTER: &str =
    "/Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/bin/simctl";

fn native_lister(path: &Path) -> Option<&Path> {
    let mut magic = [0u8; 4];
    fs::File::open(path).ok()?.read_exact(&mut magic).ok()?;
    // A 64-bit Mach-O executable or a universal binary. Never run scripts.
    matches!(u32::from_be_bytes(magic), 0xcffaedfe | 0xcafebabe | 0xcafebabf).then_some(path)
}

fn available_runtimes(data: &str) -> Option<Vec<String>> {
    let doc: serde_json::Value = serde_json::from_str(data).ok()?;
    let mut versions = Vec::new();
    for runtime in doc["runtimes"].as_array()? {
        if runtime["isAvailable"] != true {
            continue;
        }
        let Some(version) = runtime["version"].as_str() else { continue };
        let Some(id) =
            runtime["identifier"].as_str().and_then(|s| s.strip_prefix("com.apple.CoreSimulator.SimRuntime."))
        else {
            continue;
        };
        let Some((platform, _)) = id.split_once('-') else { continue };
        let platform = platform.to_ascii_lowercase();
        if platform.bytes().all(|b| b.is_ascii_alphanumeric())
            && !platform.is_empty()
            && version.split('.').all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            let os = if platform == "xros" { "visionos" } else { &platform };
            versions.push(format!("{os}-{version}"));
        }
    }
    versions.sort();
    versions.dedup();
    Some(versions)
}

impl Inventory {
    pub(crate) fn covers(&self, requirements: &Requirements) -> bool {
        self.requested.is_empty() || probe_names(requirements).iter().all(|n| self.requested.contains(n))
    }

    pub fn tags(&self) -> Vec<String> {
        let mut tags: Vec<_> = self.tools.iter().map(|(name, value)| format!("{name}={value}")).collect();
        for runtime in &self.simulator_runtimes {
            if let Some((platform, v)) = runtime.split_once('-') {
                tags.push(format!("simulator.{platform}={v}"));
            }
        }
        tags
    }

    pub fn summary(&self) -> String {
        self.tools.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join(", ")
    }
}

// Only expose a version, never arbitrary child output or installation paths.
fn version(text: &str) -> Option<String> {
    let first = text.lines().next()?;
    for word in first.split_whitespace() {
        let v = word.trim_matches(['"', ',']).trim_start_matches("go").trim_start_matches('v');
        if v.len() <= 64
            && v.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && v.contains('.')
            && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+_".contains(&b))
        {
            return Some(v.into());
        }
    }
    None
}

fn parse_version(tool: &str, text: &str) -> Option<String> {
    if tool == "browser" { browser_version(text) } else { version(text) }
}

fn browser_version(s: &str) -> Option<String> {
    // Reject diagnostics and arbitrary numbers from a broken wrapper.
    let first = s.lines().next()?;
    let value =
        ["Google Chrome for Testing ", "Google Chrome ", "Chromium ", "Chrome Headless Shell ", "HeadlessChrome "]
            .iter()
            .find_map(|prefix| first.strip_prefix(prefix))?
            .split_whitespace()
            .next()?;
    (value.len() <= 64
        && value.contains('.')
        && value.split('.').all(|p| p.parse::<u32>().is_ok() && p.bytes().all(|b| b.is_ascii_digit())))
    .then(|| value.to_string())
}

fn small_file(path: &Path) -> Option<String> {
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(65537).read_to_string(&mut text).ok()?;
    (text.len() <= 65536).then_some(text)
}

type VersionProbe = (&'static str, &'static [&'static str], &'static str);
const COMMANDS: &[VersionProbe] = &[
    ("git", &["git"], "--version"),
    ("node", &["node"], "--version"),
    ("python", &["python3"], "--version"),
    ("go", &["go"], "version"),
    ("rust", &["rustc"], "--version"),
    ("cargo", &["cargo"], "--version"),
    ("ruby", &["ruby"], "--version"),
    ("java", &["java"], "-version"),
    ("clang", &["clang"], "--version"),
    ("cmake", &["cmake"], "--version"),
    ("swift", &["swift"], "--version"),
    ("xcode", &["xcodebuild"], "-version"),
    ("docker", &["docker"], "--version"),
    ("podman", &["podman"], "--version"),
    ("bun", &["bun"], "--version"),
    ("deno", &["deno"], "--version"),
    ("zig", &["zig"], "version"),
    ("dotnet", &["dotnet"], "--version"),
    // Probe standalone headless binaries only. Never start a desktop
    // browser, invoke a package manager or search inside a checkout.
    ("browser", &["chrome-headless-shell", "chromium-headless-shell"], "--version"),
];

struct Probe {
    dirs: Vec<PathBuf>,
    blocked: Vec<PathBuf>,
    home: tempfile::TempDir,
    end: Instant,
}

impl Probe {
    fn new(excluded: Option<&Path>, deadline: Option<Instant>) -> Result<Self> {
        let cwd = env::current_dir()?;
        let blocked = cwd
            .ancestors()
            .find(|d| crate::snapshot::marker(d))
            .map(Path::to_path_buf)
            .into_iter()
            .chain(excluded.and_then(|p| p.canonicalize().ok()))
            .collect();
        let dirs = env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect();
        let end = Instant::now() + Duration::from_secs(9);
        Ok(Self { dirs, blocked, home: tempfile::tempdir()?, end: deadline.map_or(end, |d| end.min(d)) })
    }

    fn output(&self, path: &Path, args: &[&str]) -> Option<String> {
        let mut cmd = Command::new(path);
        cmd.args(args)
            .current_dir(self.home.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", self.home.path())
            .env("TMPDIR", self.home.path())
            .env("LC_ALL", "C")
            .env("GOTOOLCHAIN", "local")
            .env("GOENV", "off")
            .env("GOPROXY", "off")
            .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
            .env("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .env("XT_RUN", "inventory");
        // Apple developer tool launchers can need several seconds on
        // first use. All checks still share the same overall deadline.
        let cold = cfg!(target_os = "macos") && (path.starts_with("/usr/bin") || path == Path::new(RUNTIME_LISTER));
        let end = self.end.min(Instant::now() + Duration::from_millis(if cold { 4500 } else { 1500 }));
        let out = proc::output_limited(&mut cmd, None, Some(end), true, 65536).ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8(if out.stdout.is_empty() { out.stderr } else { out.stdout }).ok()
    }

    fn executable(&self, name: &str) -> Option<PathBuf> {
        for dir in &self.dirs {
            let file = dir.join(name);
            if shims::is_shim(&file) {
                continue;
            }
            let Ok(meta) = file.metadata() else { continue };
            if !meta.is_file() || meta.mode() & 0o111 == 0 {
                continue;
            }
            let real = file.canonicalize().ok()?;
            // If an untrusted directory shadows a tool, do not claim
            // that another binary lower down the search path will run.
            if !dir.is_absolute() || self.blocked.iter().any(|b| real.starts_with(b) || dir.starts_with(b)) {
                return None;
            }
            // Avoid developer-tool install dialogs when macOS only has a stub.
            if cfg!(target_os = "macos") && dir == Path::new("/usr/bin") {
                if name == "java"
                    && !Path::new("/Library/Java/JavaVirtualMachines")
                        .read_dir()
                        .ok()
                        .is_some_and(|mut d| d.next().is_some())
                {
                    return None;
                }
                if matches!(name, "git" | "python3" | "clang" | "swift" | "xcodebuild")
                    && !Path::new("/Applications/Xcode.app").exists()
                    && !Path::new("/Library/Developer/CommandLineTools").exists()
                    && !Path::new("/var/db/xcode_select_link").exists()
                {
                    return None;
                }
            }
            if matches!(name, "rustc" | "cargo")
                && dir.join("rustup").metadata().is_ok_and(|m| m.dev() == meta.dev() && m.ino() == meta.ino())
            {
                // Never ask rustup to install or update a toolchain during discovery.
                let rustup = env::var_os("RUSTUP_HOME")
                    .map(PathBuf::from)
                    .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".rustup")))?;
                let settings = small_file(&rustup.join("settings.toml"))?.parse::<toml::Table>().ok()?;
                let toolchain = settings.get("default_toolchain")?.as_str()?;
                if !rustup.is_absolute() || toolchain.contains('/') || toolchain.starts_with('.') {
                    return None;
                }
                let tool = rustup.join("toolchains").join(toolchain).join("bin").join(name).canonicalize().ok()?;
                return (!self.blocked.iter().any(|b| tool.starts_with(b))).then_some(tool);
            }
            if real.file_name().is_some_and(|n| matches!(n.to_str(), Some("mise" | "asdf" | "rustup" | "volta"))) {
                return None;
            }
            return Some(file);
        }
        None
    }

    fn apple_metadata(&self, inventory: &mut Inventory) {
        inventory.os_version =
            self.output(Path::new("/usr/bin/sw_vers"), &["-productVersion"]).and_then(|s| version(&s));
        if let Some(data) = self
            .output(Path::new("/usr/sbin/system_profiler"), &["SPDisplaysDataType", "-json", "-detailLevel", "mini"])
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            && let Some(rows) = data["SPDisplaysDataType"].as_array()
        {
            for row in rows {
                if let Some(model) = row["sppci_model"].as_str().or_else(|| row["_name"].as_str()) {
                    inventory.gpus.push(Gpu {
                        model: model.into(),
                        driver: row["spdisplays_metal"].as_str().map(str::to_owned),
                        driver_version: row["spdisplays_driver_version"].as_str().map(str::to_owned),
                    });
                }
            }
        }
        for entry in fs::read_dir("/Applications").into_iter().flatten().flatten().take(1024) {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("Xcode") || !name.ends_with(".app") {
                continue;
            }
            let plist = entry.path().join("Contents/Info.plist");
            if let Some(path) = plist.to_str()
                && let Some(v) = self
                    .output(Path::new("/usr/bin/plutil"), &["-extract", "CFBundleShortVersionString", "raw", path])
                    .and_then(|s| version(&s))
            {
                inventory.xcode_versions.push(v);
            }
        }
        inventory.xcode_versions.sort();
        inventory.xcode_versions.dedup();
    }
}

const MAX_TOOLS: usize = 32;

pub enum Scan {
    Capacity,
    Full,
    Tools(Vec<String>),
}

impl Scan {
    pub fn selected(names: &str) -> Result<Self> {
        Self::parse(names, false)
    }

    pub fn managed(names: &str) -> Result<Self> {
        Self::parse(names, true)
    }

    fn parse(names: &str, managed: bool) -> Result<Self> {
        anyhow::ensure!(names.len() <= if managed { 2048 } else { 256 }, "invalid tool selection");
        let mut tools = Vec::new();
        for name in names.split(',') {
            anyhow::ensure!(
                name == "simulators" || COMMANDS.iter().any(|t| t.0 == name) || (managed && managed::custom_name(name)),
                "unknown tool in software probe"
            );
            tools.push(name.to_owned());
        }
        tools.sort();
        tools.dedup();
        anyhow::ensure!(tools.len() <= MAX_TOOLS + COMMANDS.len() + 1, "too many tool probes");
        Ok(Self::Tools(tools))
    }

    pub fn inventory(self, excluded: Option<&Path>) -> Result<Option<Inventory>> {
        let tools = match self {
            Self::Capacity => return Ok(None),
            Self::Full => None,
            Self::Tools(names) => Some(names),
        };
        discover(excluded, tools, None).map(Some)
    }
}

pub(crate) fn discover(
    excluded: Option<&Path>,
    only: Option<Vec<String>>,
    deadline: Option<Instant>,
) -> Result<Inventory> {
    let probe = Probe::new(excluded, deadline)?;
    let mut inv =
        Inventory { sampled_at: time::now_s(), requested: only.clone().unwrap_or_default(), ..Default::default() };
    let inspect = |(tool, bins, arg): VersionProbe| {
        let path = bins.iter().find_map(|bin| probe.executable(bin))?;
        let measured = probe.output(&path, &[arg]).and_then(|s| parse_version(tool, &s));
        Some((tool, measured))
    };
    // A full, explicit inventory runs a bounded set of workers so that
    // a cold compiler cannot starve OS discovery or the remaining tools.
    // Ordinary admissions check only what they need, without extra threads.
    let observations = if only.is_some() {
        COMMANDS
            .iter()
            .copied()
            .filter(|(name, _, _)| inv.requested.iter().any(|key| key == name))
            .filter_map(inspect)
            .collect::<Vec<_>>()
    } else {
        std::thread::scope(|scope| -> Result<_> {
            let mut handles = Vec::new();
            for offset in 0..3 {
                handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                    COMMANDS.iter().copied().skip(offset).step_by(3).filter_map(inspect).collect::<Vec<_>>()
                })?);
            }
            if cfg!(target_os = "macos") {
                probe.apple_metadata(&mut inv);
            } else if cfg!(target_os = "linux") {
                inv.gpus = linux_gpus(Path::new("/sys/class/drm"));
                inv.os_version = small_file(Path::new("/usr/lib/os-release"))
                    .or_else(|| small_file(Path::new("/etc/os-release")))
                    .and_then(|s| {
                        s.lines().find_map(|l| l.strip_prefix("VERSION_ID=")).map(|v| v.trim_matches('"').to_owned())
                    });
            }
            let mut observations = Vec::new();
            for h in handles {
                observations.extend(h.join().map_err(|_| anyhow::anyhow!("software probe interrupted"))?);
            }
            Ok(observations)
        })?
    };
    if cfg!(target_os = "macos")
        && (only.is_none() || inv.requested.iter().any(|k| k == "simulators"))
        && (Path::new("/Applications/Xcode.app").exists() || Path::new("/var/db/xcode_select_link").exists())
    {
        if let Some(runtimes) = native_lister(Path::new(RUNTIME_LISTER))
            .and_then(|path| probe.output(path, &["list", "runtimes", "--json"]))
            .and_then(|s| available_runtimes(&s))
        {
            inv.simulator_runtimes = runtimes;
        } else {
            inv.unverified.push("simulators".into());
        }
    }
    proc::check(deadline)?;
    for (tool, version) in observations {
        if let Some(value) = version {
            inv.tools.insert(tool.into(), value);
        } else {
            inv.unverified.push(tool.into());
        }
    }
    Ok(inv)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn simulator_discovery_skips_first_launch_wrappers() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("simctl");
        assert!(native_lister(&tool).is_none());
        fs::write(&tool, "#!/bin/bash\nxcodebuild -runFirstLaunch\n").unwrap();
        assert!(native_lister(&tool).is_none());
        for magic in [0xcffaedfe_u32, 0xcafebabe, 0xcafebabf] {
            fs::write(&tool, magic.to_be_bytes()).unwrap();
            assert_eq!(native_lister(&tool), Some(tool.as_path()));
        }
    }

    #[test]
    fn simulator_discovery_skips_unavailable_runtimes() {
        let output = r#"{"runtimes":[
            {"identifier":"com.apple.CoreSimulator.SimRuntime.iOS-18-2","version":"18.2","isAvailable":true},
            {"identifier":"com.apple.CoreSimulator.SimRuntime.iOS-18-4","version":"18.4","isAvailable":false},
            {"identifier":"com.apple.CoreSimulator.SimRuntime.xrOS-2-0","version":"2.0","isAvailable":true}
        ]}"#;
        assert_eq!(available_runtimes(output).unwrap(), ["ios-18.2", "visionos-2.0"]);
        assert!(Scan::selected("xcode,simulators").is_ok());
        assert!(Scan::selected("custom-executable").is_err());
        assert!(Scan::managed("node,custom-executable").is_ok());
        for name in ["", "xt", "xtd", "bin", "../foo", "foo --help", "foo;exit", "rustc", "xcodebuild", "nodejs"] {
            assert!(Scan::managed(name).is_err(), "{name}");
        }
    }

    #[test]
    fn linux_drm_inventory_skips_connectors_and_preserves_driver_version() {
        let dir = tempfile::tempdir().unwrap();
        let card = dir.path().join("card1/device");
        let driver = dir.path().join("amdgpu");
        fs::create_dir_all(&card).unwrap();
        fs::create_dir_all(driver.join("module")).unwrap();
        fs::write(driver.join("module/version"), "6.11.0\n").unwrap();
        std::os::unix::fs::symlink(&driver, card.join("driver")).unwrap();
        fs::write(card.join("device"), "0x1111\n").unwrap();
        fs::write(card.join("vendor"), "0x1002\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("card1"), dir.path().join("card1-HDMI-A-1")).unwrap();
        let cards = linux_gpus(dir.path());
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].model, "0x1002:0x1111");
        assert_eq!(cards[0].driver.as_deref(), Some("amdgpu"));
        assert_eq!(cards[0].driver_version.as_deref(), Some("6.11.0"));
    }

    #[test]
    fn harvest_versions_without_raw_output() {
        assert_eq!(version("go version go1.24.2 darwin/arm64").as_deref(), Some("1.24.2"));
        assert_eq!(version("v20.11.0\nignored").as_deref(), Some("20.11.0"));
        assert_eq!(version("openjdk version \"21.0.5\" 2024-10-15").as_deref(), Some("21.0.5"));
        assert_eq!(version("error\nclient 2.9"), None);
    }
}
