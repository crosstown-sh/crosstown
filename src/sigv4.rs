//! AWS Signature Version 4. One canonical form and signing key serve S3's
//! presigned URLs and the header-signed API calls of the EC2 driver. The
//! secret only ever feeds the HMAC chain. It is never part of a header,
//! URL or error.
use anyhow::{Context, Result, ensure};
use ring::{digest, hmac};
use std::sync::Arc;
use zeroize::Zeroizing;

pub(crate) const ALGORITHM: &str = "AWS4-HMAC-SHA256";

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|v| format!("{v:02x}")).collect()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

fn mac(secret: &[u8], value: &str) -> hmac::Tag {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret), value.as_bytes())
}

/// The request time as SigV4 writes it, and its day: ("20150830T123600Z", "20150830").
pub(crate) fn stamp(now: u64) -> (String, String) {
    let (y, m, d, h, min, s) = crate::time::civil(now);
    let day = format!("{y:04}{m:02}{d:02}");
    (format!("{day}T{h:02}{min:02}{s:02}Z"), day)
}

/// RFC 3986 encoding as SigV4 requires: unreserved characters stay, every
/// other byte becomes %XX in upper case.
pub(crate) fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The signature over a canonical request in one day's scope. The scope's
/// key is derived from the secret and dropped as soon as it has signed.
pub(crate) fn signature(secret: &str, date: &str, region: &str, service: &str, canonical: &str) -> String {
    let day = &date[..8];
    let scope = format!("{day}/{region}/{service}/aws4_request");
    let to_sign = format!("{ALGORITHM}\n{date}\n{scope}\n{}", sha256_hex(canonical.as_bytes()));
    let seed = Zeroizing::new(format!("AWS4{secret}"));
    let mut key = mac(seed.as_bytes(), day);
    for part in [region, service, "aws4_request"] {
        key = mac(key.as_ref(), part);
    }
    hex(mac(key.as_ref(), &to_sign).as_ref())
}

/// An access key, with the session token that temporary keys carry. Not
/// `Debug`, so a secret can't reach a log through a formatter.
pub(crate) struct Credentials {
    access_key_id: String,
    secret: Zeroizing<String>,
    token: Option<Zeroizing<String>>,
}

impl Credentials {
    /// Checked for AWS's own shapes, without ever naming the values.
    pub(crate) fn new(access_key_id: &str, secret: &str, token: Option<&str>) -> Result<Self> {
        ensure!(
            (16..=128).contains(&access_key_id.len())
                && access_key_id.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
            "the AWS access key ID must be 16 to 128 upper-case letters and digits"
        );
        let base64 = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b));
        ensure!((16..=128).contains(&secret.len()) && base64(secret), "the AWS secret access key is malformed");
        if let Some(t) = token {
            ensure!((16..=8192).contains(&t.len()) && base64(t), "the AWS session token is malformed");
        }
        Ok(Self {
            access_key_id: access_key_id.to_owned(),
            secret: Zeroizing::new(secret.to_owned()),
            token: token.map(|t| Zeroizing::new(t.to_owned())),
        })
    }
}

/// Signs requests to one service in one region with the Authorization header.
pub(crate) struct Signer {
    credentials: Arc<Credentials>,
    region: String,
    service: &'static str,
}

impl Signer {
    pub(crate) fn new(credentials: Arc<Credentials>, region: &str, service: &'static str) -> Self {
        Self { credentials, region: region.to_owned(), service }
    }

    /// The headers to add to a request: its date, the session token if any,
    /// and the authorization. Every header in `headers` is signed too, as
    /// is the host the URL names and the exact body.
    pub(crate) fn headers(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        now: u64,
    ) -> Result<Vec<(String, String)>> {
        let (date, _) = stamp(now);
        let mut added = vec![("X-Amz-Date".to_owned(), date.clone())];
        if let Some(token) = &self.credentials.token {
            added.push(("X-Amz-Security-Token".to_owned(), token.as_str().to_owned()));
        }
        let all: Vec<(String, String)> = headers.iter().chain(&added).cloned().collect();
        let (canonical, signed) = canonical_request(method, url, &all, &sha256_hex(body))?;
        let signature = signature(&self.credentials.secret, &date, &self.region, self.service, &canonical);
        let (_, day) = stamp(now);
        added.push((
            "Authorization".to_owned(),
            format!(
                "{ALGORITHM} Credential={}/{day}/{}/{}/aws4_request, SignedHeaders={signed}, Signature={signature}",
                self.credentials.access_key_id, self.region, self.service
            ),
        ));
        Ok(added)
    }
}

/// The canonical request and its signed header list. The host comes from
/// the URL, as the HTTP client sends it.
pub(crate) fn canonical_request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    payload: &str,
) -> Result<(String, String)> {
    let url = url::Url::parse(url).context("invalid AWS request URL")?;
    let host = url.host_str().context("AWS request URL has no host")?;
    let host = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    // Each segment as the URL carries it, encoded once more (all but S3).
    let path = url.path();
    let uri = if path.is_empty() { "/".to_owned() } else { path.split('/').map(encode).collect::<Vec<_>>().join("/") };
    let mut query: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (encode(&k), encode(&v))).collect();
    query.sort();
    let query = query.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
    let mut lines: Vec<(String, String)> = vec![("host".to_owned(), host)];
    for (name, value) in headers {
        let name = name.to_ascii_lowercase();
        ensure!(name != "host" && name != "authorization", "AWS signing takes the host from the URL");
        ensure!(!value.contains(['\r', '\n']), "invalid AWS header value");
        lines.push((name, value.split_whitespace().collect::<Vec<_>>().join(" ")));
    }
    lines.sort();
    ensure!(lines.windows(2).all(|w| w[0].0 != w[1].0), "repeated AWS header");
    let signed = lines.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canonical_headers: String = lines.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    Ok((format!("{method}\n{uri}\n{query}\n{canonical_headers}\n{signed}\n{payload}"), signed))
}

#[cfg(test)]
mod tests {
    use super::*;

    // AWS's published SigV4 test suite, as kept in awslabs/aws-c-auth under
    // tests/aws-signing-test-suite/v4. Every case signs for us-east-1 and
    // the service "service" at 2015-08-30T12:36:00Z.
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
    const AT: u64 = 1_440_938_160;

    // The suite's key ID is shorter than any real one, so build it directly.
    fn signer(token: Option<&str>) -> Signer {
        let credentials = Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret: Zeroizing::new(SECRET.into()),
            token: token.map(|t| Zeroizing::new(t.into())),
        };
        Signer::new(Arc::new(credentials), "us-east-1", "service")
    }

    fn authorization(headers: &[(String, String)]) -> &str {
        &headers.iter().find(|(k, _)| k == "Authorization").unwrap().1
    }

    fn owned(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn the_time_is_written_as_sigv4_expects() {
        assert_eq!(stamp(AT), ("20150830T123600Z".to_owned(), "20150830".to_owned()));
    }

    #[test]
    fn get_vanilla() {
        let h = signer(None).headers("GET", "https://example.amazonaws.com/", &[], b"", AT).unwrap();
        assert_eq!(
            authorization(&h),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert_eq!(h[0], ("X-Amz-Date".to_owned(), "20150830T123600Z".to_owned()));
    }

    #[test]
    fn get_vanilla_query_order_key_case() {
        let url = "https://example.amazonaws.com/?Param2=value2&Param1=value1";
        let (canonical, _) =
            canonical_request("GET", url, &owned(&[("X-Amz-Date", "20150830T123600Z")]), &sha256_hex(b"")).unwrap();
        assert_eq!(
            canonical,
            "GET\n/\nParam1=value1&Param2=value2\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let h = signer(None).headers("GET", url, &[], b"", AT).unwrap();
        assert!(
            authorization(&h).ends_with("Signature=b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500")
        );
    }

    #[test]
    fn post_x_www_form_urlencoded() {
        let body = b"Param1=value1";
        let headers = owned(&[
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Content-Length", "13"),
            ("x-amz-content-sha256", &sha256_hex(body)),
        ]);
        let h = signer(None).headers("POST", "https://example.amazonaws.com/", &headers, body, AT).unwrap();
        assert_eq!(
            authorization(&h),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=content-length;content-type;host;x-amz-content-sha256;x-amz-date, Signature=d3875051da38690788ef43de4db0d8f280229d82040bfac253562e56c3f20e0b"
        );
    }

    #[test]
    fn post_header_key_sort() {
        let h = signer(None)
            .headers("POST", "https://example.amazonaws.com/", &owned(&[("My-Header1", "value1")]), b"", AT)
            .unwrap();
        assert!(authorization(&h).contains("SignedHeaders=host;my-header1;x-amz-date,"));
        assert!(
            authorization(&h).ends_with("Signature=c5410059b04c1ee005303aed430f6e6645f61f4dc9e1461ec8f8916fdf18852c")
        );
    }

    #[test]
    fn get_vanilla_with_session_token() {
        let token = "6e86291e8372ff2a2260956d9b8aae1d763fbf315fa00fa31553b73ebf194267";
        let h = signer(Some(token)).headers("GET", "https://example.amazonaws.com/", &[], b"", AT).unwrap();
        assert_eq!(h[1], ("X-Amz-Security-Token".to_owned(), token.to_owned()));
        assert_eq!(
            authorization(&h),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date;x-amz-security-token, Signature=07ec1639c89043aa0e3e2de82b96708f198cceab042d4a97044c66dd9f74e7f8"
        );
        // The secret is only ever an HMAC key.
        assert!(h.iter().all(|(_, v)| !v.contains(SECRET)));
    }

    #[test]
    fn credentials_are_checked_without_echoing_them() {
        let err = Credentials::new("akid-lower", SECRET, None).err().unwrap().to_string();
        assert!(!err.contains("akid-lower"));
        let err = Credentials::new("AKIAIOSFODNN7EXAMPLE", "short", None).err().unwrap().to_string();
        assert!(!err.contains("short"));
        assert!(Credentials::new("AKIAIOSFODNN7EXAMPLE", "has spaces in it, not base64", None).is_err());
        assert!(Credentials::new("AKIAIOSFODNN7EXAMPLE", SECRET, Some("tok\nen0123456789abcdef")).is_err());
        assert!(Credentials::new("AKIAIOSFODNN7EXAMPLE", SECRET, Some(&"A".repeat(64))).is_ok());
        assert!(encode("a b/c~").eq("a%20b%2Fc~"));
    }
}
