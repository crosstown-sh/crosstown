//! Resolve Git LFS v1 pointers from the selected index and local object
//! store. The worker receives ordinary Git blobs, never a download token.
use super::Repo;
use anyhow::{Context, Result, ensure};
use ring::digest::{Context as Digest, SHA256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

struct Pointer<'a> {
    oid: &'a str,
    size: u64,
}

fn parse(bytes: &[u8]) -> Result<Option<Pointer<'_>>> {
    if !bytes.starts_with(b"version https://git-lfs.github.com/spec/")
        && !bytes.starts_with(b"version https://hawser.github.com/spec/")
    {
        return Ok(None);
    }
    let invalid = "malformed or unsupported Git LFS pointer";
    let mut lines = std::str::from_utf8(bytes)?.strip_suffix('\n').context(invalid)?.split('\n');
    ensure!(
        matches!(
            lines.next(),
            Some("version https://git-lfs.github.com/spec/v1" | "version https://hawser.github.com/spec/v1")
        ),
        "{invalid}"
    );
    let oid = lines.next().and_then(|l| l.strip_prefix("oid sha256:")).context(invalid)?;
    ensure!(oid.len() == 64 && oid.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{invalid}");
    let size = lines.next().and_then(|l| l.strip_prefix("size ")).context(invalid)?;
    let value = size.parse::<u64>().context(invalid)?;
    ensure!(value.to_string() == size && lines.next().is_none(), "{invalid}");
    Ok(Some(Pointer { oid, size: value }))
}

impl Repo {
    fn lfs_blob(&self, pointer: &Pointer<'_>) -> Result<String> {
        let oid = pointer.oid;
        let common = PathBuf::from(self.git(["rev-parse", "--path-format=absolute", "--git-common-dir"], &[])?)
            .canonicalize()?;
        let path = common.join("lfs/objects").join(&oid[..2]).join(&oid[2..4]).join(oid);
        let missing = || format!("Git LFS object {oid} is unavailable. Fetch it locally before sending this tree");
        ensure!(path.canonicalize().with_context(missing)? == path, "refusing a redirected Git LFS object");
        let mut object = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .with_context(missing)?;
        let meta = object.metadata()?;
        ensure!(meta.is_file() && meta.len() == pointer.size, "Git LFS object size mismatch");
        // Hash exactly the bytes passed to Git, even if a concurrent writer
        // replaces the cache entry. Keep large objects off the heap.
        let mut copy = tempfile::NamedTempFile::new()?;
        let mut digest = Digest::new(&SHA256);
        let mut buffer = vec![0; 128 * 1024];
        let mut remaining = pointer.size;
        loop {
            crate::proc::check(self.deadline)?;
            let n = object.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            remaining = remaining.checked_sub(n as u64).context("Git LFS object grew")?;
            digest.update(&buffer[..n]);
            copy.write_all(&buffer[..n])?;
        }
        let actual: String = digest.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
        ensure!(remaining == 0 && actual == oid, "Git LFS object failed SHA-256 verification");
        self.git(
            [OsStr::new("hash-object"), OsStr::new("-w"), OsStr::new("--no-filters"), copy.path().as_os_str()],
            &[],
        )
    }

    pub(super) fn expand_lfs(&self, staged: &[u8], env: &[(&str, &OsStr)], intercepted: bool) -> Result<()> {
        // Use the attributes from this revision, even when the caller has
        // since removed them or checked out a different commit.
        if !staged.split(|&b| b == 0).any(|r| r.ends_with(b"\t.gitattributes") || r.ends_with(b"/.gitattributes")) {
            return Ok(());
        }
        let mut names = Vec::new();
        let mut files = Vec::new();
        for row in staged.split(|&b| b == 0).filter(|r| r.starts_with(b"100644 ") || r.starts_with(b"100755 ")) {
            let tab = row.iter().position(|b| *b == b'\t').context("invalid Git entry")?;
            let path = &row[tab + 1..];
            let oid = std::str::from_utf8(&row[7..tab])?.strip_suffix(" 0").context("unresolved file conflict")?;
            names.extend_from_slice(path);
            names.push(0);
            files.push((&row[..6], oid, path));
        }
        let attrs = self.git_input(["check-attr", "--cached", "-z", "--stdin", "filter"], env, Some(&names))?;
        let mut fields = attrs.split(|&b| b == 0);
        let mut filtered = Vec::new();
        let mut ids = String::new();
        for (mode, oid, path) in files {
            ensure!(fields.next() == Some(path) && fields.next() == Some(b"filter"), "unexpected Git attributes");
            if fields.next().context("missing filter")? == b"lfs" {
                filtered.push((mode, oid, path));
                ids.push_str(oid);
                ids.push('\n');
            }
        }
        if filtered.is_empty() {
            return Ok(());
        }
        ensure!(!intercepted, "keeping a checkout with Git LFS filters local");
        // A materialised blob (including a previous --input snapshot) may
        // itself be gigabytes. Inspect only the small pointer candidates.
        let sizes = self.git_input(["cat-file", "--batch-check=%(objectsize)"], env, Some(ids.as_bytes()))?;
        let mut sizes = std::str::from_utf8(&sizes)?.lines();
        let mut replacements = Vec::new();
        let mut cache = BTreeMap::new();
        for (mode, oid, path) in filtered {
            let size = sizes.next().context("missing Git blob size")?.parse::<u64>()?;
            if size == 0 || size >= 1024 {
                continue;
            }
            let bytes = self.git_bytes(["cat-file", "blob", oid], env)?;
            let name = Path::new(OsStr::from_bytes(path)).display();
            let Some(pointer) = parse(&bytes).with_context(|| format!("reading Git LFS file {name}"))? else {
                continue;
            };
            let blob = match cache.entry(oid) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(self.lfs_blob(&pointer).with_context(|| format!("materialising Git LFS file {name}"))?)
                }
            };
            replacements.extend_from_slice(mode);
            write!(replacements, " {blob}\t")?;
            replacements.extend_from_slice(path);
            replacements.push(0);
        }
        if !replacements.is_empty() {
            self.git_input(["update-index", "-z", "--index-info"], env, Some(&replacements))?;
        }
        Ok(())
    }
}
