//! Only fixed filenames and authenticated digests can reach the transport.
use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::collections::BTreeMap;
use std::env::consts::{ARCH, OS};
use std::io::{Read, Write};
use zeroize::Zeroizing;

pub(super) const MAX_BINARY: u64 = 128 * 1024 * 1024;
const LIFETIME: u64 = 14 * 86400;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binary {
    pub sha256: String,
    pub length: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Release {
    channel: String,
    os: String,
    arch: String,
    protocol: String,
    pub sequence: u64,
    pub version: String,
    pub rollout: u8,
    issued: u64,
    pub expires: u64,
    pub xt: Binary,
    pub xtd: Binary,
    // Omission keeps previously signed releases byte-for-byte compatible.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workers: BTreeMap<String, Binary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<desktop::Desktop>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Signed {
    pub release: Release,
    signature: String,
}

fn name(channel: &str) -> Result<String> {
    ensure!(
        !channel.is_empty()
            && channel.len() <= 40
            && channel.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "invalid channel"
    );
    Ok(format!("{channel}-{OS}-{ARCH}.json"))
}

impl Release {
    fn payload(&self) -> Result<Vec<u8>> {
        let mut bytes = b"crosstown/release/v1\0".to_vec();
        serde_json::to_writer(&mut bytes, self)?;
        Ok(bytes)
    }

    pub fn id(&self) -> Result<String> {
        Ok(identity::hex(ring::digest::digest(&ring::digest::SHA256, &self.payload()?).as_ref()))
    }

    pub fn fresh(&self) -> Result<()> {
        let now = crate::time::now_s();
        ensure!(self.issued <= now && now < self.expires, "release is expired or not yet valid");
        Ok(())
    }
}

impl Signed {
    pub fn verify(&self, key: &str, channel: &str) -> Result<()> {
        let r = &self.release;
        identity::verify(key, &r.payload()?, &self.signature).context("invalid release signature")?;
        ensure!(r.channel == channel && r.os == OS && r.arch == ARCH, "wrong release channel or platform");
        ensure!(r.protocol == crate::WORKER_PROTOCOL, "unsupported worker protocol {}", r.protocol);
        ensure!(
            r.sequence > 0 && r.rollout <= 100 && r.issued < r.expires && r.expires - r.issued <= LIFETIME,
            "invalid release metadata"
        );
        ensure!(
            !r.version.is_empty()
                && r.version.len() <= 64
                && r.version.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b)),
            "invalid release version"
        );
        ensure!(
            r.workers.len() <= 16 && r.workers.keys().all(|k| workers::valid_key(k)),
            "invalid release worker platforms"
        );
        if let Some(desktop) = &r.desktop {
            desktop.validate(r)?;
        }
        for binary in
            [&r.xt, &r.xtd].into_iter().chain(r.workers.values()).chain(r.desktop.iter().flat_map(|d| d.binaries()))
        {
            ensure!(digest_name(&binary.sha256) && (1..=MAX_BINARY).contains(&binary.length), "invalid release object");
        }
        Ok(())
    }
}

// GitHub serves releases/latest/download/NAME with a redirect to the tagged
// release and another to its storage host. The signature and digests carry
// the trust, so a redirect adds no authority. Every hop must stay on HTTPS,
// and no credentials or cookies are ever sent.
const MAX_REDIRECTS: u32 = 4;

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(MAX_REDIRECTS)
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into()
}

pub(super) enum Feed {
    Disk(PathBuf),
    Https(url::Url),
}

impl Feed {
    pub fn open(source: &str) -> Result<Self> {
        if Path::new(source).is_absolute() {
            return Ok(Self::Disk(source.into()));
        }
        let url = url::Url::parse(source).context("expected an absolute directory or HTTPS URL")?;
        ensure!(
            source.starts_with("https://")
                && url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path().ends_with('/'),
            "expected an HTTPS directory ending in / without credentials, query or fragment"
        );
        Ok(Self::Https(url))
    }

    fn get(&self, file: &str, max: u64, writer: &mut impl Write) -> Result<u64> {
        let mut copy = |r: &mut dyn Read| -> Result<u64> {
            let n = std::io::copy(&mut r.take(max + 1), writer)?;
            ensure!(n <= max, "oversize release object");
            Ok(n)
        };
        match self {
            Self::Disk(dir) => copy(&mut regular(&dir.join(file))?),
            Self::Https(base) => {
                let mut res = agent().get(base.join(file)?.as_str()).header("Accept-Encoding", "identity").call()?;
                ensure!(res.status() == 200, "release download failed with {}", res.status());
                copy(&mut res.body_mut().as_reader())
            }
        }
    }

    pub fn latest(&self, pin: &Pin) -> Result<Signed> {
        let mut data = Vec::new();
        self.get(&name(&pin.channel)?, MAX_JSON, &mut data)?;
        let signed: Signed = serde_json::from_slice(&data)?;
        signed.verify(&pin.key, &pin.channel)?;
        signed.release.check_kind(pin)?;
        signed.release.fresh()?;
        Ok(signed)
    }

    pub fn download(&self, binary: &Binary, path: &Path, executable: bool) -> Result<()> {
        let mut out = File::create_new(path)?;
        ensure!(self.get(&binary.sha256, binary.length, &mut out)? == binary.length, "short release object");
        out.set_permissions(fs::Permissions::from_mode(if executable { 0o500 } else { 0o644 }))?;
        out.sync_all()?;
        Ok(())
    }
}

#[derive(clap::Args)]
pub(crate) struct Publish {
    /// Directory containing the built xt and xtd for this OS and architecture
    #[arg(long)]
    from: PathBuf,
    /// Publish the complete extracted Crosstown.app or Linux Crosstown directory from --from
    #[arg(long, conflicts_with = "workers")]
    desktop: bool,
    /// Additional native xtd for another platform. Repeat once per platform
    #[arg(long = "worker", value_name = "PATH")]
    workers: Vec<PathBuf>,
    /// Existing local release directory
    #[arg(long)]
    into: PathBuf,
    /// Package version as printed by xt --version
    #[arg(long)]
    release: String,
    #[arg(long, default_value = "stable")]
    channel: String,
    /// Strictly increasing within this channel and platform
    #[arg(long)]
    sequence: u64,
    #[arg(long, default_value_t = 100)]
    rollout: u8,
}

fn signing_key() -> Result<Ed25519KeyPair> {
    let mut seed = Zeroizing::new([0u8; 33]);
    let mut input = std::io::stdin().lock();
    input.read_exact(&mut seed[..32]).context("expected exactly 32 seed bytes on stdin")?;
    ensure!(input.read(&mut seed[32..])? == 0, "expected exactly 32 seed bytes on stdin");
    Ed25519KeyPair::from_seed_unchecked(&seed[..32]).map_err(|_| anyhow::anyhow!("invalid signing seed"))
}

pub(super) fn public_key() -> Result<String> {
    Ok(identity::hex(signing_key()?.public_key().as_ref()))
}

impl Publish {
    pub(super) fn object(&self, path: &Path) -> Result<Binary> {
        let mut tmp = tempfile::NamedTempFile::new_in(&self.into)?;
        let length = std::io::copy(&mut regular(path)?.take(MAX_BINARY + 1), &mut tmp)?;
        ensure!((1..=MAX_BINARY).contains(&length), "invalid size for {}", path.display());
        let sha256 = crate::helper_version(tmp.path())?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.into.join(&sha256))?;
        Ok(Binary { length, sha256 })
    }

    pub fn run(self) -> Result<()> {
        let key = signing_key()?;
        let public = identity::hex(key.public_key().as_ref());
        let destination = self.into.join(name(&self.channel)?);
        let _lock = lock(&self.into)?;
        let prior = if destination.try_exists()? {
            let old: Signed = json(&destination)?;
            old.verify(&public, &self.channel)?;
            ensure!(self.sequence > old.release.sequence, "release sequence must increase");
            Some(old.release)
        } else {
            None
        };
        let (bin, paths, desktop) = if self.desktop {
            let app = self.from.canonicalize()?;
            ensure!(self.from.symlink_metadata()?.is_dir(), "expected a desktop directory");
            let d = desktop::Desktop::publish(&self, &app)?;
            let (bin, paths) = desktop::from(&app);
            (bin, paths, Some(d))
        } else {
            (self.from.clone(), self.workers.clone(), None)
        };
        ensure!(paths.len() <= 16, "too many worker platforms");
        let mut workers = BTreeMap::new();
        for path in &paths {
            let object = self.object(path)?;
            let mut data = Vec::new();
            regular(&self.into.join(&object.sha256))?.take(MAX_BINARY + 1).read_to_end(&mut data)?;
            let platform = workers::identify(&data, &self.release)
                .with_context(|| format!("invalid worker {}", path.display()))?;
            ensure!(workers::valid_key(&platform), "the local worker already covers {platform}");
            ensure!(workers.insert(platform.clone(), object).is_none(), "duplicate worker for {platform}");
        }
        let issued = crate::time::now_s();
        let release = Release {
            xt: self.object(&bin.join("xt"))?,
            xtd: self.object(&bin.join("xtd"))?,
            workers,
            desktop,
            channel: self.channel,
            os: OS.into(),
            arch: ARCH.into(),
            protocol: crate::WORKER_PROTOCOL.into(),
            sequence: self.sequence,
            version: self.release,
            rollout: self.rollout,
            issued,
            expires: issued + LIFETIME,
        };
        if let Some(previous) = prior {
            previous.check_successor(&release)?;
        }
        let signature = identity::hex(key.sign(&release.payload()?).as_ref());
        let signed = Signed { release, signature };
        signed.verify(&public, &signed.release.channel)?;
        if self.desktop {
            // Exercise the actual sealed objects, not the source directory.
            // A failed check must never replace an existing channel manifest.
            let stage = tempfile::tempdir()?;
            // macOS may expose its temporary directory through /var -> /private/var.
            let dir = stage.path().canonicalize()?;
            signed.release.download(&Feed::Disk(self.into.clone()), &dir)?;
            smoke(&dir, &signed.release)?;
        }
        sync(&self.into)?;
        write_json(&destination, &signed)?;
        println!("{}", destination.display());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_correctly_signed_metadata_must_fit_this_installation() {
        let pair = Ed25519KeyPair::from_seed_unchecked(&[17; 32]).unwrap();
        let key = identity::hex(pair.public_key().as_ref());
        let now = crate::time::now_s();
        let binary = || Binary { length: 1, sha256: "aa".repeat(32) };
        let check = |change: fn(&mut Release)| -> Result<()> {
            let mut r = Release {
                channel: "stable".to_owned(),
                os: OS.into(),
                arch: ARCH.into(),
                protocol: crate::WORKER_PROTOCOL.into(),
                sequence: 1,
                version: "1".to_owned(),
                rollout: 100,
                issued: now,
                expires: now + LIFETIME,
                xt: binary(),
                xtd: binary(),
                workers: BTreeMap::new(),
                desktop: None,
            };
            change(&mut r);
            let signature = identity::hex(pair.sign(&r.payload()?).as_ref());
            let offer = Signed { release: r, signature };
            offer.verify(&key, "stable")?;
            offer.release.fresh()
        };
        check(|_| {}).unwrap();
        assert!(check(|r| r.channel = "nightly".into()).is_err());
        assert!(check(|r| r.os = "different".into()).is_err());
        assert!(check(|r| r.arch = "different".into()).is_err());
        assert!(check(|r| r.protocol = "99".into()).is_err());
        assert!(check(|r| r.xtd.sha256 = "../bad".into()).is_err());
        assert!(check(|r| r.xt.length = MAX_BINARY + 1).is_err());
        assert!(check(|r| r.rollout = 101).is_err());
        assert!(check(|r| r.sequence = 0).is_err());
        assert!(check(|r| r.expires += 1).is_err());
        assert!(check(|r| r.issued += 3600).is_err());
        assert!(
            check(|r| {
                r.expires = r.issued;
                r.issued -= 10
            })
            .is_err()
        );
    }

    #[test]
    fn no_implicit_source_or_credential_forwarding() {
        for url in [
            "feed",
            "http://example.org/",
            "https://name:key@example.org/",
            "https://example.org/feed",
            "https://example.org/?key",
            "https://example.org/#key",
            "file:///tmp/",
        ] {
            assert!(Feed::open(url).is_err(), "{url}");
        }
        Feed::open("https://example.org/releases/").unwrap();
        Feed::open("/tmp/releases").unwrap();
        assert!(name("../bad").is_err());
    }

    // The transport refuses plain HTTP for every request, and so for every
    // redirect hop, before it opens a connection.
    #[test]
    fn transport_never_leaves_https() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = url::Url::parse(&format!("http://{}/feed/", listener.local_addr().unwrap())).unwrap();
        let err = Feed::Https(base).get("stable-linux-x86_64.json", MAX_JSON, &mut Vec::new()).unwrap_err();
        assert!(matches!(err.downcast_ref::<ureq::Error>(), Some(ureq::Error::RequireHttpsOnly(_))), "{err:#}");
        listener.set_nonblocking(true).unwrap();
        assert!(listener.accept().is_err(), "no connection was attempted");
        let config = agent();
        assert!(config.config().https_only());
        assert_eq!(config.config().max_redirects(), MAX_REDIRECTS);
        assert!(config.config().max_redirects_will_error());
    }

    // Manual check against a public GitHub release with a stable asset name:
    // cargo test --locked --lib update::feed::tests::github_latest_download -- --ignored
    #[test]
    #[ignore = "contacts github.com"]
    fn github_latest_download_follows_its_redirects() {
        let feed = Feed::open("https://github.com/jqlang/jq/releases/latest/download/").unwrap();
        // Reaching the asset proves both redirects were followed. The cap stops the download.
        let err = feed.get("jq-linux-amd64", 4096, &mut Vec::new()).unwrap_err();
        assert_eq!(err.to_string(), "oversize release object");
        let err = feed.get("no-such-asset.json", 4096, &mut Vec::new()).unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }
}
