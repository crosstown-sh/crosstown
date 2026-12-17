//! The worker gets one create-only URL. The signing key and authority to
//! read objects stay on the client. Neither URL is part of a run record.
use super::*;
use crate::{
    config::{Config, expand_home},
    time,
};
use std::{
    fs,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    time::Duration,
};
use url::Url;
use zeroize::Zeroizing;

pub(super) const MAX_FILES_BYTES: u64 = 1 << 30;
pub(super) const MAX_OBJECT: u64 = MAX_FILES_BYTES + (1 << 20);

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Store {
    endpoint: String,
    region: String,
    access_key_id: String,
    secret_file: String,
    #[serde(default = "threshold")]
    threshold_bytes: u64,
    #[serde(default = "expiry")]
    expires_secs: u64,
}
fn threshold() -> u64 {
    32 << 20
}
fn expiry() -> u64 {
    3600
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Upload {
    store: String,
    location: String,
    authorization: String,
    threshold: u64,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct Object {
    pub store: String,
    pub location: String,
    pub bytes: u64,
    pub sha256: String,
}

fn endpoint(value: &str) -> Result<Url> {
    let url = Url::parse(value).ok().context("invalid artifact store URL")?;
    ensure!(
        value.len() <= 2048
            && value == url.as_str().trim_end_matches('/')
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https"
                || (url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some()))
            && (url.path() == "/" || url.path()[1..].split('/').all(valid_name)),
        "expected a canonical HTTPS bucket URL with simple path components and no trailing slash"
    );
    Ok(url)
}

impl Store {
    pub(crate) fn validate(&self, name: &str) -> Result<()> {
        ensure!(valid_name_for_artifact(name), "invalid store name");
        endpoint(&self.endpoint)?;
        ensure!(
            valid_name(&self.region)
                && self.region.len() <= 64
                && valid_name(&self.access_key_id)
                && self.access_key_id.len() <= 128,
            "invalid S3 region or access key ID"
        );
        ensure!(expand_home(&self.secret_file).is_absolute(), "secret_file must be absolute or start with ~/");
        ensure!(self.threshold_bytes <= MAX_BYTES, "threshold_bytes exceeds 128 MiB");
        ensure!((60..=604800).contains(&self.expires_secs), "expires_secs must be between 60 and 604800");
        Ok(())
    }

    fn secret(&self) -> Result<Zeroizing<String>> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(expand_home(&self.secret_file))
            .context("cannot open artifact store secret_file")?;
        let meta = file.metadata()?;
        // SAFETY: geteuid has no preconditions.
        ensure!(
            meta.is_file() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() },
            "artifact store secret_file must be private to its owner (0600)"
        );
        let mut secret = Zeroizing::new(String::with_capacity(4097));
        file.take(4097).read_to_string(&mut secret)?;
        ensure!(
            secret.len() <= 4096 && !secret.trim().is_empty() && secret.trim().bytes().all(|c| c.is_ascii_graphic()),
            "invalid artifact store secret"
        );
        Ok(secret)
    }

    // AWS SigV4 query authentication. All caller-supplied components are
    // restricted to URL-safe characters before signing. Sign the condition
    // so another holder of the URL cannot turn a create into an overwrite.
    fn sign(&self, url: &Url, put: bool, secret: &str, now: u64) -> String {
        let (date, day) = crate::sigv4::stamp(now);
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
        let (method, condition, headers) =
            if put { ("PUT", "if-none-match:*\n", "host;if-none-match") } else { ("GET", "", "host") };
        let expires = self.expires_secs;
        let algorithm = crate::sigv4::ALGORITHM;
        let query = format!(
            "X-Amz-Algorithm={algorithm}&X-Amz-Credential={}%2F{}&X-Amz-Date={date}&X-Amz-Expires={expires}&X-Amz-SignedHeaders={}",
            self.access_key_id,
            scope.replace('/', "%2F"),
            headers.replace(';', "%3B")
        );
        // S3 encodes the path once, so its canonical request is built here.
        let canonical =
            format!("{method}\n{}\n{query}\nhost:{host}\n{condition}\n{headers}\nUNSIGNED-PAYLOAD", url.path());
        let signature = crate::sigv4::signature(secret, &date, &self.region, "s3", &canonical);
        format!("{query}&X-Amz-Signature={signature}")
    }

    fn location(&self, id: &str) -> String {
        format!("{}/{}.zip", self.endpoint, id)
    }

    pub(super) fn authorize(&self, name: &str, id: &str) -> Result<Upload> {
        let location = self.location(id);
        let url = endpoint(&location)?;
        let authorization = self.sign(&url, true, self.secret()?.trim(), time::now_s());
        Ok(Upload { store: name.into(), location, authorization, threshold: self.threshold_bytes })
    }
}

fn client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(120)))
        .proxy(None)
        .build()
        .into()
}

impl Upload {
    pub(super) fn validate(&self) -> Result<()> {
        endpoint(&self.location)?;
        ensure!(
            valid_name_for_artifact(&self.store)
                && self.threshold <= MAX_BYTES
                && self.authorization.len() <= 1024
                && self.authorization.starts_with("X-Amz-Algorithm=AWS4-HMAC-SHA256&")
                && self.authorization.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.%=&".contains(&c)),
            "invalid artifact upload request"
        );
        Ok(())
    }

    pub(super) fn permitted(&self, work: &Path, id: &str) -> Result<()> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(work.join("artifact-stores"))
            .context("worker has no artifact-stores allowlist")?;
        ensure!(file.metadata()?.is_file(), "expected worker artifact-stores file");
        let mut allowed = String::new();
        file.take(65537).read_to_string(&mut allowed)?;
        ensure!(
            allowed.len() <= 65536
                && allowed.lines().any(|line| endpoint(line).is_ok() && self.location == format!("{line}/{id}.zip")),
            "worker does not allow this artifact destination"
        );
        Ok(())
    }

    pub(super) fn required(&self, bytes: u64) -> bool {
        bytes >= self.threshold
    }

    pub(super) fn put(&self, mut file: File) -> Result<Object> {
        let bytes = file.metadata()?.len();
        file.rewind()?;
        let sha256 = hash_copy(&mut file, std::io::sink(), bytes)?;
        file.rewind()?;
        let url = format!("{}?{}", self.location, self.authorization);
        let response = client()
            .put(url)
            .header("If-None-Match", "*")
            .send(file)
            .map_err(|_| anyhow::anyhow!("artifact upload failed, check the endpoint and signing lifetime"))?;
        ensure!(response.status().as_u16() == 200, "artifact upload failed (HTTP {})", response.status().as_u16());
        Ok(Object { store: self.store.clone(), location: self.location.clone(), bytes, sha256 })
    }
}

impl Object {
    pub(super) fn check(&self, upload: &Upload, total: u64) -> Result<()> {
        ensure!(
            self.store == upload.store
                && self.location == upload.location
                && (total..=total + (1 << 20)).contains(&self.bytes)
                && self.sha256.len() == 64
                && self.sha256.bytes().all(|c| c.is_ascii_hexdigit()),
            "incorrect artifact object receipt"
        );
        Ok(())
    }

    pub(super) fn download(&self, id: &str) -> Result<File> {
        let mut config = Config::load()?;
        let store = config.artifact_stores.get_mut(&self.store).context("artifact store is no longer configured")?;
        ensure!(self.location == store.location(id), "artifact store location has changed");
        let mut url = endpoint(&self.location)?;
        store.expires_secs = store.expires_secs.min(300);
        let query = store.sign(&url, false, store.secret()?.trim(), time::now_s());
        url.set_query(Some(&query));
        let mut response = client()
            .get(url.as_str())
            .header("Accept-Encoding", "identity")
            .call()
            .map_err(|_| anyhow::anyhow!("artifact download failed"))?;
        ensure!(response.status().as_u16() == 200, "artifact download failed (HTTP {})", response.status().as_u16());
        let mut file = tempfile::tempfile()?;
        let hash = hash_copy(response.body_mut().as_reader(), &mut file, self.bytes)
            .map_err(|_| anyhow::anyhow!("incomplete or oversized artifact download"))?;
        ensure!(hash == self.sha256, "artifact object digest mismatch");
        file.rewind()?;
        Ok(file)
    }
}

#[test]
fn published_sigv4_example() {
    // https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sigv4-query-string-auth.html
    let store = Store {
        endpoint: "https://examplebucket.s3.amazonaws.com".into(),
        region: "us-east-1".into(),
        access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
        secret_file: String::new(),
        threshold_bytes: 1,
        expires_secs: 86400,
    };
    let url = endpoint(&format!("{}/test.txt", store.endpoint)).unwrap();
    let query = store.sign(&url, false, "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", 1369353600);
    assert!(query.ends_with("aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"));
}
