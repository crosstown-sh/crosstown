//! A desktop generation is the exact packager tree. Only local constants
//! determine filenames. A feed cannot request extraction at arbitrary paths.
use super::{
    feed::{Binary, Publish},
    *,
};
use std::collections::{BTreeMap, BTreeSet};

const MAC: bool = cfg!(target_os = "macos");
const APP: &str = if MAC { "Crosstown.app" } else { "Crosstown" };
const BIN: &str = if MAC { "Contents/MacOS" } else { "bin" };
const WORKERS: &str = if MAC { "Contents/Resources/Workers" } else { "libexec/crosstown" };
const TRAY: &str = if MAC { "Contents/MacOS/xt-tray" } else { "bin/xt-tray" };
const TICKET: &str = "Contents/CodeResources";
const MAC_FILES: &[&str] = &[
    "Contents/Info.plist",
    "Contents/_CodeSignature/CodeResources",
    "Contents/Resources/Assets.car",
    "Contents/Resources/Credits.txt",
    "Contents/Resources/Crosstown.icns",
];
const LINUX_FILES: &[&str] = &["Credits.txt", "README.txt", "SHA256SUMS"];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Desktop {
    files: BTreeMap<String, Binary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    team: Option<String>,
}

fn assets(ticket: bool) -> impl Iterator<Item = &'static str> {
    let resources = if MAC { MAC_FILES } else { LINUX_FILES };
    resources.iter().copied().chain([TRAY]).chain(ticket.then_some(TICKET))
}

fn platforms() -> impl Iterator<Item = &'static str> {
    ["linux-arm64", "linux-x64"].into_iter().filter(|key| workers::valid_key(key))
}

fn tree(app: &Path, ticket: bool) -> Result<()> {
    let mut expected = BTreeSet::new();
    for path in assets(ticket)
        .map(PathBuf::from)
        .chain(["xt", "xtd"].map(|name| Path::new(BIN).join(name)))
        .chain(platforms().map(|key| Path::new(WORKERS).join(format!("xtd-{key}"))))
    {
        expected.extend(path.ancestors().map(Path::to_owned));
    }
    let mut dirs = vec![PathBuf::new()];
    ensure!(app.symlink_metadata()?.is_dir(), "expected an extracted desktop application");
    expected.remove(Path::new(""));
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(app.join(&dir))? {
            let entry = entry?;
            let relative = dir.join(entry.file_name());
            let ty = entry.file_type()?;
            ensure!(
                expected.remove(&relative) && (ty.is_dir() || ty.is_file()),
                "unexpected desktop entry {}",
                relative.display()
            );
            if ty.is_dir() {
                dirs.push(relative);
            }
        }
    }
    ensure!(expected.is_empty(), "incomplete desktop installation");
    Ok(())
}

#[cfg(target_os = "macos")]
fn signature(app: &Path) -> Result<Option<String>> {
    let inspect = |path: &Path, args: &[&str]| -> Result<_> {
        let out = crate::proc::output_limited(
            Command::new("/usr/bin/codesign").args(args).arg(path).env_clear(),
            None,
            Some(Instant::now() + Duration::from_secs(30)),
            true,
            16384,
        )?;
        ensure!(out.status.success(), "invalid desktop code signature");
        Ok(String::from_utf8(out.stderr)?)
    };
    inspect(app, &["--verify", "--strict", "--deep", "--all-architectures"])?;
    let info = inspect(app, &["-d", "--verbose=2"])?;
    let team = info.lines().find_map(|s| s.strip_prefix("TeamIdentifier=")).context("missing Mac signing identity")?;
    if team == "not set" {
        return Ok(None);
    }
    ensure!(team.len() == 10 && team.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()), "invalid Mac team");
    for id in ["tray", "xt", "xtd"] {
        let requirement = format!(
            "-R=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[subject.OU] = \"{team}\" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and identifier \"io.crosstown.{id}\""
        );
        let path = if id == "tray" { app.to_owned() } else { app.join(BIN).join(id) };
        inspect(&path, &["--verify", "--strict", &requirement])?;
        let details = inspect(&path, &["-d", "--verbose=4"])?;
        ensure!(
            details.lines().any(|l| l.starts_with("Timestamp="))
                && details.lines().any(|l| l.starts_with("CodeDirectory ") && l.contains("runtime")),
            "expected timestamped hardened Mac programs"
        );
    }
    Ok(Some(team.to_owned()))
}

#[cfg(not(target_os = "macos"))]
fn signature(_: &Path) -> Result<Option<String>> {
    Ok(None)
}

impl Desktop {
    pub(super) fn publish(p: &Publish, app: &Path) -> Result<Self> {
        let ticket = MAC && app.join(TICKET).try_exists()?;
        tree(app, ticket)?;
        let team = signature(app)?;
        let mut files = BTreeMap::new();
        for name in assets(ticket) {
            files.insert(name.into(), p.object(&app.join(name))?);
        }
        Ok(Self { files, team })
    }
    pub(super) fn binaries(&self) -> impl Iterator<Item = &Binary> {
        self.files.values()
    }
    pub(super) fn validate(&self, r: &Release) -> Result<()> {
        let ticket = self.files.contains_key(TICKET);
        ensure!(
            if MAC { ticket == self.team.is_some() } else { !ticket && self.team.is_none() },
            "expected a complete signed Mac app with its stapled ticket, or a local development build"
        );
        ensure!(
            assets(ticket).count() == self.files.len() && assets(ticket).all(|k| self.files.contains_key(k)),
            "invalid desktop file list"
        );
        ensure!(
            r.workers.len() == platforms().count() && platforms().all(|k| r.workers.contains_key(k)),
            "incomplete desktop worker set"
        );
        Ok(())
    }
    fn check(&self, app: &Path) -> Result<()> {
        tree(app, self.files.contains_key(TICKET))?;
        for (file, binary) in &self.files {
            let _bytes = workers::checked_bytes(app, file, binary, if file == TRAY { 0o500 } else { 0o644 })?;
        }
        for name in ["xt", "xtd", "xt-tray"] {
            let mut header = [0u8; 64];
            regular(&app.join(BIN).join(name))?.read_exact(&mut header)?;
            workers::inspect(&header, crate::config::host_os(), crate::config::host_arch())
                .with_context(|| format!("wrong desktop platform for {name}"))?;
        }
        ensure!(signature(app)? == self.team, "unexpected Mac signing team");
        Ok(())
    }
}

pub(super) fn from(app: &Path) -> (PathBuf, Vec<PathBuf>) {
    (app.join(BIN), platforms().map(|key| app.join(WORKERS).join(format!("xtd-{key}"))).collect())
}

impl Release {
    pub(super) fn bin(&self, dir: &Path) -> PathBuf {
        if self.desktop.is_some() { dir.join(APP).join(BIN) } else { dir.to_owned() }
    }
    pub(super) fn check_desktop(&self, dir: &Path) -> Result<()> {
        if let Some(d) = &self.desktop {
            d.check(&dir.join(APP))?;
        }
        Ok(())
    }
    pub(super) fn check_kind(&self, pin: &Pin) -> Result<()> {
        ensure!(
            pin.desktop == self.desktop.is_some(),
            "release type differs from installation, use --desktop for a desktop channel"
        );
        if let Some(d) = &self.desktop {
            ensure!(
                !MAC || d.team.is_some() || Path::new(&pin.source).is_absolute(),
                "ad hoc Mac builds require a local feed"
            );
        }
        Ok(())
    }
    pub(super) fn check_successor(&self, next: &Release) -> Result<()> {
        ensure!(self.desktop.is_some() == next.desktop.is_some(), "release type changed");
        if let Some(old) = &self.desktop
            && old.team.is_some()
        {
            ensure!(
                next.desktop.as_ref().and_then(|d| d.team.as_ref()) == old.team.as_ref(),
                "Mac signing team changed"
            );
        }
        Ok(())
    }
    pub(super) fn download(&self, feed: &Feed, dir: &Path) -> Result<()> {
        let bin = self.bin(dir);
        let workers_dir = if let Some(desktop) = &self.desktop {
            let app = dir.join(APP);
            for (file, binary) in &desktop.files {
                let path = app.join(file);
                fs::create_dir_all(path.parent().context("missing resource directory")?)?;
                feed.download(binary, &path, file == TRAY)?;
            }
            let resources = app.join(WORKERS);
            fs::create_dir_all(&resources)?;
            resources
        } else {
            dir.to_owned()
        };
        feed.download(&self.xt, &bin.join("xt"), true)?;
        feed.download(&self.xtd, &bin.join("xtd"), true)?;
        for (key, object) in &self.workers {
            feed.download(object, &workers_dir.join(format!("xtd-{key}")), self.desktop.is_none())
                .with_context(|| format!("download {key} worker"))?;
        }
        if self.desktop.is_some() {
            for leaf in [bin, workers_dir, dir.join(APP).join("Contents/_CodeSignature")] {
                if leaf.exists() {
                    for folder in leaf.ancestors().take_while(|p| *p != dir) {
                        sync(folder)?;
                    }
                }
            }
        }
        Ok(())
    }
    pub(super) fn worker_dir(&self, bin: &Path) -> Result<PathBuf> {
        if self.desktop.is_none() {
            return Ok(bin.into());
        }
        let app = bin.ancestors().nth(Path::new(BIN).components().count()).context("missing desktop root")?;
        let path = app.join(WORKERS);
        ensure!(path.canonicalize()? == path, "unexpected desktop worker directory");
        Ok(path)
    }
}

pub(super) fn generation(bin: &Path) -> &Path {
    let layout = Path::new(APP).join(BIN);
    if bin.ends_with(&layout) {
        return bin.ancestors().nth(layout.components().count()).unwrap_or(bin);
    }
    bin
}

#[cfg(test)]
mod tests {
    use super::*;

    // The console serves bundled fonts, so every package carries their licences.
    #[test]
    fn a_desktop_tree_must_carry_the_font_credits() {
        let credits = if MAC { "Contents/Resources/Credits.txt" } else { "Credits.txt" };
        assert!(assets(false).any(|name| name == credits));
        let app = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = assets(false)
            .map(PathBuf::from)
            .chain(["xt", "xtd"].map(|name| Path::new(BIN).join(name)))
            .chain(platforms().map(|key| Path::new(WORKERS).join(format!("xtd-{key}"))))
            .collect();
        for file in &files {
            fs::create_dir_all(app.path().join(file).parent().unwrap()).unwrap();
            fs::write(app.path().join(file), b"x").unwrap();
        }
        tree(app.path(), false).unwrap();
        fs::remove_file(app.path().join(credits)).unwrap();
        assert!(tree(app.path(), false).unwrap_err().to_string().contains("incomplete"));
        fs::write(app.path().join("Credits.txt.orig"), b"x").unwrap();
        assert!(tree(app.path(), false).is_err());
    }
}
