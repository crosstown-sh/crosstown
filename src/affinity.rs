//! Cache keys are placement hints, never proof that two commands have
//! identical inputs. Snapshot-backed targets key the exact tree being sent.
use std::{fs, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

use ring::digest::{Context, SHA256};

use crate::{config::Target, snapshot::Repo};

fn digest(bytes: &[u8]) -> String {
    ring::digest::digest(&SHA256, bytes).as_ref().iter().map(|v| format!("{v:02x}")).collect()
}

pub fn snapshot(t: &Target, repo: &Repo, commit: &str) -> Option<String> {
    if t.cache_key_files.is_empty() {
        return None;
    }
    let mut input = Vec::new();
    for name in &t.cache_key_files {
        let id = repo.blob(commit, name)?;
        input.extend_from_slice(name.as_bytes());
        input.push(0);
        input.extend_from_slice(id.as_bytes());
        input.push(0);
    }
    Some(digest(&input))
}

/// Never follow a link outside the workspace or block opening a pipe. An
/// absent or oversized input disables the exact match for this request.
pub fn local(t: &Target, root: &Path) -> Option<String> {
    if t.cache_key_files.is_empty() {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let mut ctx = Context::new(&SHA256);
    let mut remaining = 64 * 1024 * 1024u64;
    for name in &t.cache_key_files {
        let path = root.join(name);
        if !path.canonicalize().ok()?.starts_with(&root) {
            return None;
        }
        let file =
            fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > remaining {
            return None;
        }
        remaining -= meta.len();
        ctx.update(name.as_bytes());
        ctx.update(&[0]);
        ctx.update(&meta.len().to_be_bytes());
        let mut reader = file.take(meta.len());
        let mut buf = [0; 16384];
        while reader.limit() > 0 {
            let n = reader.read(&mut buf).ok()?;
            if n == 0 {
                return None;
            }
            ctx.update(&buf[..n]);
        }
    }
    Some(ctx.finish().as_ref().iter().map(|v| format!("{v:02x}")).collect())
}
