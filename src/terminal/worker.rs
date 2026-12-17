//! Direct attachment deliberately has no local run directory. Input starts
//! only after the worker has accepted this signer and locked the keyboard.
use super::*;

pub(crate) fn attach_worker(command: Command, sig: &Signals) -> Result<i32> {
    let mut tunnel = Tunnel::open_with(command, Stdio::inherit())?;
    let stream = &mut tunnel.stream;
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;
    let mut header = [0; 2];
    stream.read_exact(&mut header).context("worker did not accept this attachment")?;
    ensure!(header == [0, 0], "invalid worker attachment");
    let _raw = Raw::enter()?;
    let mut restoring = interactive_size().is_some();
    let _reset = restore::Reset(restoring);
    let mut out = io::stdout().lock();
    let mut buf = [0u8; 16384];
    let mut size = None;
    let mut keyboard = true;
    let mut detaching = None;
    while sig.stop().is_none() {
        let mut fds = [
            libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: if keyboard && !restoring { 0 } else { -1 }, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: both descriptors are borrowed for the poll, or disabled with -1.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, 80) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        if fds[0].revents != 0 {
            stream.read_exact(&mut header).context("worker disconnected, check the session before repeating input")?;
            let len = u16::from_be_bytes(header) as usize;
            match len {
                65533 if restoring => restoring = false,
                65535 if detaching.is_some() => return Ok(0),
                65534 => {
                    stream.read_exact(&mut buf[..1])?;
                    return Ok(buf[0].into());
                }
                1..=16384 => {
                    stream.read_exact(&mut buf[..len])?;
                    out.write_all(&buf[..len])?;
                    out.flush()?;
                }
                _ => anyhow::bail!("invalid worker output frame"),
            }
        }
        if restoring {
            continue;
        }
        if let Some(end) = detaching {
            ensure!(Instant::now() < end, "worker did not confirm detach");
            continue;
        }
        let next = window();
        if size != Some(next) {
            stream.write_all(&[0, 0])?;
            stream.write_all(&next)?;
            size = Some(next);
        }
        if fds[1].revents != 0 {
            let n = io::stdin().read(&mut buf[..4096])?;
            keyboard = n != 0;
            let count = buf[..n].iter().position(|&c| c == 0x1d).unwrap_or(n);
            if count > 0 {
                stream.write_all(&(count as u16).to_be_bytes())?;
                stream.write_all(&buf[..count])?;
            }
            if count < n {
                keyboard = false;
                detaching = Some(Instant::now() + Duration::from_secs(6));
                stream.write_all(&DETACH)?;
            }
        }
    }
    Ok(0)
}
