//! Oracle Cloud's request signatures (HTTP signature v1, rsa-sha256), for the
//! oracle kind. The key lives in memory only; messages name it, never show it.
//!
//! A GET signs `date (request-target) host`. A POST or PUT also signs the body:
//! `x-content-sha256 content-type content-length`, an empty body included.

use anyhow::{Context, Result, anyhow, bail};
use ring::{
    digest,
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};

use super::base64_encode;

pub struct Signer {
    key_id: String,
    key: RsaKeyPair,
    rng: SystemRandom,
}

impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signer").field("key_id", &self.key_id).finish_non_exhaustive()
    }
}

impl Signer {
    /// `pem` is the API key: PKCS#8 (BEGIN PRIVATE KEY) or PKCS#1 (BEGIN RSA PRIVATE KEY).
    pub fn new(tenancy: &str, user: &str, fingerprint: &str, pem: &str) -> Result<Signer> {
        let key = if let Some(der) = pem_body(pem, "PRIVATE KEY")? {
            RsaKeyPair::from_pkcs8(&der)
        } else if let Some(der) = pem_body(pem, "RSA PRIVATE KEY")? {
            RsaKeyPair::from_der(&der)
        } else {
            bail!("the Oracle API key isn't a PEM private key ({} characters)", pem.len());
        }
        .map_err(|e| anyhow!("the Oracle API key isn't an RSA key of 2048 to 8192 bits ({e})"))?;
        Ok(Signer { key_id: format!("{tenancy}/{user}/{fingerprint}"), key, rng: SystemRandom::new() })
    }

    /// The headers a request needs, Authorization last. `url` is the whole URL as it
    /// will be sent (path and query already encoded); `now_s` sets the date.
    pub fn headers(&self, method: &str, url: &str, body: Option<&[u8]>, now_s: u64) -> Result<Vec<(String, String)>> {
        let date = http_date(now_s);
        let method = method.to_ascii_lowercase();
        let with_body = matches!(method.as_str(), "post" | "put" | "patch");
        let mut headers = vec![("date".to_string(), date.clone())];
        let mut names = vec!["date", "(request-target)", "host"];
        let mut lines = vec![signing_string(&method, url, &date)?];
        if with_body {
            let body = body.unwrap_or_default();
            let sha = base64_encode(digest::digest(&digest::SHA256, body).as_ref());
            let len = body.len().to_string();
            for (k, v) in
                [("x-content-sha256", sha), ("content-type", "application/json".into()), ("content-length", len)]
            {
                lines.push(format!("{k}: {v}"));
                names.push(k);
                // content-length is the client's to send; it is signed with the same value.
                if k != "content-length" {
                    headers.push((k.to_string(), v));
                }
            }
        }
        let text = lines.join("\n");
        let mut sig = vec![0u8; self.key.public().modulus_len()];
        self.key
            .sign(&RSA_PKCS1_SHA256, &self.rng, text.as_bytes(), &mut sig)
            .map_err(|_| anyhow!("signing failed"))?;
        headers.push((
            "authorization".into(),
            format!(
                "Signature version=\"1\",keyId=\"{}\",algorithm=\"rsa-sha256\",headers=\"{}\",signature=\"{}\"",
                self.key_id,
                names.join(" "),
                base64_encode(&sig)
            ),
        ));
        Ok(headers)
    }
}

/// The start of what a request's signature covers: date, request target and host. A body's
/// headers follow it. Apart, so a test can hold it to Oracle's documented example.
pub fn signing_string(method: &str, url: &str, date: &str) -> Result<String> {
    let (host, target) = host_and_target(url)?;
    Ok(format!("date: {date}\n(request-target): {} {target}\nhost: {host}", method.to_ascii_lowercase()))
}

/// ("host[:port]", "/path?query") of a URL, the port only when the URL names one, as
/// the client's Host header carries it.
fn host_and_target(url: &str) -> Result<(String, String)> {
    let rest = url.split_once("://").map(|(_, r)| r).context("not a URL")?;
    let (host, target) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if host.is_empty() || host.contains('@') {
        bail!("can't sign a request to {url:?}");
    }
    Ok((host.to_ascii_lowercase(), target.to_string()))
}

/// "Thu, 05 Jan 2014 21:31:40 GMT"
pub fn http_date(secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (y, mo, d, h, mi, s) = crate::time::civil(secs);
    let wd = DAYS[((secs / 86400) % 7) as usize];
    format!("{wd}, {d:02} {} {y:04} {h:02}:{mi:02}:{s:02} GMT", MONTHS[(mo - 1) as usize])
}

/// The DER inside a PEM block of this label, or None if there is none.
fn pem_body(pem: &str, label: &str) -> Result<Option<Vec<u8>>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let Some(start) = pem.find(&begin) else { return Ok(None) };
    let rest = &pem[start + begin.len()..];
    let stop = rest.find(&end).context("the PEM block has no end")?;
    let text: String = rest[..stop].chars().filter(|c| !c.is_whitespace()).collect();
    base64_decode(&text).map(Some).context("the PEM block isn't base64")
}

fn base64_decode(text: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => bail!("not base64"),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

    use super::*;

    /// A key made for these tests only (openssl genpkey, RSA 2048), and its public half as
    /// PKCS#1 DER, base64.
    pub const TEST_KEY: &str = include_str!("../../tests/data/oci-test-key.pem");
    const TEST_PUBLIC: &str = include_str!("../../tests/data/oci-test-key.pub.b64");

    #[test]
    fn the_signing_string_is_oracles_example() {
        // Oracle's "Request Signatures" page: its GET example, as it gives the string.
        let url = "https://iaas.us-phoenix-1.oraclecloud.com/20160918/instances?availabilityDomain=Pjwf%3A%20PHX-AD-1&compartmentId=ocid1.compartment.oc1..aaaaaaaam3we6vgnherjq5q2idnccdflvjsnog7mlr6rtdb25gilchfeyjxa&displayName=TeamXInstances&volumeId=ocid1.volume.oc1.phx.abyhqljrgvttnlx73nmrwfaux7kcvzfs3s66izvxf2h4lgvyndsdsnoiwr5q";
        let want = "date: Thu, 05 Jan 2014 21:31:40 GMT\n(request-target): get /20160918/instances?availabilityDomain=Pjwf%3A%20PHX-AD-1&compartmentId=ocid1.compartment.oc1..aaaaaaaam3we6vgnherjq5q2idnccdflvjsnog7mlr6rtdb25gilchfeyjxa&displayName=TeamXInstances&volumeId=ocid1.volume.oc1.phx.abyhqljrgvttnlx73nmrwfaux7kcvzfs3s66izvxf2h4lgvyndsdsnoiwr5q\nhost: iaas.us-phoenix-1.oraclecloud.com";
        // Its date says Thursday, though 5 Jan 2014 was a Sunday: the string is used as given.
        assert_eq!(signing_string("GET", url, "Thu, 05 Jan 2014 21:31:40 GMT").unwrap(), want);
        assert_eq!(http_date(1_388_957_500), "Sun, 05 Jan 2014 21:31:40 GMT");
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(1_796_736_118), "Tue, 08 Dec 2026 13:21:58 GMT");
    }

    fn verify(headers: &[(String, String)], text: &str) -> bool {
        let auth = &headers.iter().find(|(k, _)| k == "authorization").unwrap().1;
        let sig = auth.rsplit_once("signature=\"").unwrap().1.trim_end_matches('"');
        let public = base64_decode(TEST_PUBLIC.trim()).unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, public)
            .verify(text.as_bytes(), &base64_decode(sig).unwrap())
            .is_ok()
    }

    #[test]
    fn a_get_signs_date_target_and_host() {
        let s = Signer::new("T", "U", "aa:bb", TEST_KEY).unwrap();
        let h = s.headers("GET", "http://127.0.0.1:8123/20160918/instances/x", None, 1_388_957_500).unwrap();
        let auth = &h.last().unwrap().1;
        assert!(auth.starts_with("Signature version=\"1\",keyId=\"T/U/aa:bb\",algorithm=\"rsa-sha256\",headers=\"date (request-target) host\""), "{auth}");
        let text =
            "date: Sun, 05 Jan 2014 21:31:40 GMT\n(request-target): get /20160918/instances/x\nhost: 127.0.0.1:8123";
        assert!(verify(&h, text));
        assert!(!verify(&h, &text.replace("/x", "/y")), "another path doesn't verify");
    }

    #[test]
    fn a_post_signs_its_body_even_an_empty_one() {
        let s = Signer::new("T", "U", "aa:bb", TEST_KEY).unwrap();
        let url = "https://iaas.eu-frankfurt-1.oraclecloud.com/20160918/instances/i?action=START";
        let h = s.headers("POST", url, None, 1_388_957_500).unwrap();
        let get = |k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        // SHA-256 of nothing.
        assert_eq!(get("x-content-sha256").unwrap(), "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=");
        assert_eq!(get("content-length"), None, "the client sends content-length");
        assert!(
            get("authorization")
                .unwrap()
                .contains("headers=\"date (request-target) host x-content-sha256 content-type content-length\"")
        );
        let text = "date: Sun, 05 Jan 2014 21:31:40 GMT\n(request-target): post /20160918/instances/i?action=START\nhost: iaas.eu-frankfurt-1.oraclecloud.com\nx-content-sha256: 47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\ncontent-type: application/json\ncontent-length: 0";
        assert!(verify(&h, text));
        let put = s.headers("PUT", url, Some(b"{\"a\":1}"), 1_388_957_500).unwrap();
        assert!(!verify(&put, text), "a body changes the signature");
    }

    #[test]
    fn a_bad_key_is_refused_without_showing_it() {
        let e = Signer::new("T", "U", "f", "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----").unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("isn't an RSA key"), "{msg}");
        assert!(!msg.contains("AAAA"));
        let e = Signer::new("T", "U", "f", "secret text").unwrap_err();
        assert!(!format!("{e:#}").contains("secret"));
    }
}
