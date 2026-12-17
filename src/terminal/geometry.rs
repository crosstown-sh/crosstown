//! Sizes observed by the client that owns the run log. Keep this optional:
//! a broken journal must never prevent resizing or attaching a keyboard.
use std::{
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

const RECORD: usize = 12;
const LIMIT: u64 = RECORD as u64 * 65_536;

fn open(path: &Path, append: bool) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .create(append)
        .append(append)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > LIMIT || meta.len() % RECORD as u64 != 0 {
        return Err(io::Error::other("invalid terminal size history"));
    }
    Ok(file)
}

// The attachment lock serialises writers. Use the log length rather than
// the reader's cursor, which might still be catching up to live output.
pub(super) fn record(path: &Path, offset: u64, size: [u8; 4]) -> io::Result<()> {
    let mut file = open(path, true)?;
    if file.metadata()?.len() < LIMIT {
        let mut record = [0; RECORD];
        record[..8].copy_from_slice(&offset.to_be_bytes());
        record[8..].copy_from_slice(&size);
        file.write_all(&record)?;
    }
    Ok(())
}

pub(crate) fn history(path: &Path, end: u64) -> io::Result<Vec<(u64, u16, u16)>> {
    let file = open(path, false)?;
    let mut bytes = Vec::new();
    file.take(LIMIT).read_to_end(&mut bytes)?;
    decode(&bytes, end)
}

fn decode(bytes: &[u8], end: u64) -> io::Result<Vec<(u64, u16, u16)>> {
    if bytes.len() as u64 > LIMIT || !bytes.len().is_multiple_of(RECORD) {
        return Err(io::Error::other("invalid terminal size history length"));
    }
    let mut sizes = Vec::new();
    let mut previous = 0;
    for item in bytes.as_chunks::<RECORD>().0 {
        let offset = u64::from_be_bytes(item[..8].try_into().unwrap());
        if offset < previous || offset > end {
            return Err(io::Error::other("out of order terminal sizes"));
        }
        let rows = u16::from_be_bytes([item[8], item[9]]).max(1);
        let columns = u16::from_be_bytes([item[10], item[11]]).max(1);
        sizes.push((offset, rows, columns));
        previous = offset;
    }
    Ok(sizes)
}

// The worker holds the exclusive keyboard lock. Its length is a fixed
// boundary even if the program keeps writing during reconnect. There are
// no transcript bytes or keyboard events on this return channel.
const MAGIC: &[u8; 4] = b"XTS1";
const UNAVAILABLE: u32 = u32::MAX;

pub(super) fn send(dir: &Path, mut out: impl Write) -> io::Result<()> {
    let end = std::fs::metadata(dir.join("log"))?.len();
    let sizes = match history(&dir.join("terminal-sizes"), end) {
        Ok(sizes) => Some(sizes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    };
    let mut frame = Vec::with_capacity(16 + sizes.as_ref().map_or(0, Vec::len) * RECORD);
    frame.extend_from_slice(MAGIC);
    frame.extend_from_slice(&end.to_be_bytes());
    frame.extend_from_slice(&sizes.as_ref().map_or(UNAVAILABLE, |v| v.len() as u32).to_be_bytes());
    for (offset, rows, cols) in sizes.unwrap_or_default() {
        frame.extend_from_slice(&offset.to_be_bytes());
        frame.extend_from_slice(&rows.to_be_bytes());
        frame.extend_from_slice(&cols.to_be_bytes());
    }
    out.write_all(&frame)?;
    out.flush()
}

fn read_frame(mut read: impl FnMut(&mut [u8]) -> anyhow::Result<()>) -> anyhow::Result<(u64, Option<Vec<u8>>)> {
    let mut header = [0; 16];
    read(&mut header)?;
    if &header[..4] != MAGIC {
        anyhow::bail!("unexpected worker keyboard handshake");
    }
    let end = u64::from_be_bytes(header[4..12].try_into().unwrap());
    let count = u32::from_be_bytes(header[12..].try_into().unwrap());
    if count == UNAVAILABLE {
        return Ok((end, None));
    }
    if u64::from(count) > LIMIT / RECORD as u64 {
        anyhow::bail!("worker sent too many window changes");
    }
    let mut bytes = vec![0; count as usize * RECORD];
    read(&mut bytes)?;
    Ok((end, Some(bytes)))
}

// Return the first offset at which an existing browser view might be
// stale. A resize at exactly the checkpoint will be replayed normally.
pub(super) fn synchronize(
    stream: &UnixStream,
    log: &File,
    path: &Path,
    mut check: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<Option<u64>> {
    use anyhow::{Context, ensure};
    let until = Instant::now() + Duration::from_secs(20);
    // A timeout on read_exact alone restarts after each partial read.
    // Bound the whole handshake and remain responsive to cancellation.
    use std::os::fd::AsRawFd;
    let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let frame = read_frame(|mut rest| {
        let mut socket = stream;
        while !rest.is_empty() {
            ensure!(Instant::now() < until, "timed out waiting for keyboard handoff");
            // SAFETY: the borrowed stream remains open during poll. It has
            // a single reader until this handshake finishes.
            let ready = unsafe { libc::poll(&mut fd, 1, 200) };
            if ready <= 0 {
                let err = io::Error::last_os_error();
                if ready < 0 && err.kind() != io::ErrorKind::Interrupted {
                    return Err(err.into());
                }
                check()?;
                continue;
            }
            match socket.read(rest) {
                Ok(0) => anyhow::bail!("worker refused or closed the keyboard channel"),
                Ok(n) => rest = &mut rest[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => check()?,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    });
    let (end, bytes) = frame.context("worker did not confirm keyboard access and terminal state")?;
    let new = bytes.as_deref().map(|b| decode(b, end)).transpose()?;
    while log.metadata()?.len() < end {
        check()?;
        ensure!(Instant::now() < until, "terminal output has not caught up, reconnect after the worker is reachable");
        std::thread::sleep(Duration::from_millis(25));
    }
    check()?;
    let (Some(bytes), Some(new)) = (bytes, new) else {
        return Ok(None);
    };
    let old = history(path, u64::MAX).unwrap_or_default();
    let common = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let changed = old.get(common).into_iter().chain(new.get(common)).map(|s| s.0).min();
    if changed.is_some() || path.exists() && old.is_empty() {
        crate::state::write_atomic(path, &bytes)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn waits_for_fixed_prefix_then_replaces_history_once() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path();
        std::fs::write(host.join("log"), b"private").unwrap();
        let path = host.join("terminal-sizes");
        record(&path, 2, [0, 10, 0, 44]).unwrap();
        record(&path, 5, [0, 13, 0, 68]).unwrap();
        record(&path, 5, [0, 12, 0, 56]).unwrap();
        let local = host.join("client");
        record(&local, 2, [0, 10, 0, 44]).unwrap();
        record(&local, 4, [0, 13, 0, 68]).unwrap();
        let log = tempfile::tempfile().unwrap();
        let (mut worker, client) = UnixStream::pair().unwrap();
        send(host, &worker).unwrap();
        // Additional live data and the later detach reply must be left
        // alone. We only need the 7 bytes that existed at handoff.
        worker.write_all(&[255, 255]).unwrap();
        let mut checks = 0;
        let changed = synchronize(&client, &log, &local, || {
            checks += 1;
            if checks == 1 {
                assert_eq!(history(&local, 7)?.len(), 2);
                (&log).write_all(b"private and live")?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(changed, Some(4));
        assert!(checks >= 2);
        let mut reply = [0; 2];
        (&client).read_exact(&mut reply).unwrap();
        assert_eq!(reply, [255, 255]);
        assert_eq!(history(&local, 7).unwrap(), history(&path, 7).unwrap());
        send(host, &worker).unwrap();
        assert_eq!(synchronize(&client, &log, &local, || Ok(())).unwrap(), None);
    }

    #[test]
    fn broken_or_abandoned_handoffs_never_publish_partial_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path();
        std::fs::write(host.join("log"), b"private").unwrap();
        record(&host.join("terminal-sizes"), 7, [0, 10, 0, 44]).unwrap();
        let path = host.join("client");
        record(&path, 0, [0, 12, 0, 66]).unwrap();
        let log = tempfile::tempfile().unwrap();
        let mut valid = Vec::new();
        send(host, &mut valid).unwrap();
        assert_eq!(valid.len(), 28);
        assert!(!valid.windows(7).any(|v| v == b"private"));
        let mut bad = valid.clone();
        bad[0] = 0;
        let mut excess = valid.clone();
        excess[12..16].copy_from_slice(&65537u32.to_be_bytes());
        let mut future = valid.clone();
        future[16..24].copy_from_slice(&8u64.to_be_bytes());
        for frame in [&bad[..], &excess, &valid[..27], &future, &valid] {
            let (mut worker, client) = UnixStream::pair().unwrap();
            worker.write_all(frame).unwrap();
            drop(worker);
            let err = synchronize(&client, &log, &path, || anyhow::bail!("cancelled")).unwrap_err();
            assert_eq!(err.to_string() == "cancelled", frame == valid, "{err:#}");
            assert_eq!(history(&path, 7).unwrap(), [(0, 12, 66)]);
        }
    }

    #[test]
    fn geometry_keeps_same_offset_resizes_and_rejects_bad_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sizes");
        record(&path, 9, [0, 33, 1, 2]).unwrap();
        record(&path, 9, [0, 24, 0, 80]).unwrap();
        assert_eq!(history(&path, 9).unwrap(), [(9, 33, 258), (9, 24, 80)]);
        assert!(history(&path, 8).is_err());
        record(&path, 8, [0, 24, 0, 80]).unwrap();
        assert!(history(&path, 10).is_err());
        std::fs::write(&path, [0; 11]).unwrap();
        assert!(history(&path, 10).is_err());
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        assert!(record(&alias, 0, [0; 4]).is_err());
        assert_eq!(std::fs::metadata(path).unwrap().len(), 11);
    }
}
