//! One bounded input block in flight. Each response drains both output
//! pipes before offering more credit, including while stdin is blocked.
//! EOF is a separate event so an idle launch can keep its control pipe.
use super::*;
use crate::proc;
use rustls::{ClientConnection, ServerConnection, StreamOwned};
use std::{
    fs::File,
    os::{
        fd::{AsFd, AsRawFd},
        unix::process::CommandExt,
    },
    process::{Child, Stdio},
};

pub(super) type ServerIo = StreamOwned<ServerConnection, tls::Timed>;
type ClientIo = StreamOwned<ClientConnection, tls::Timed>;
const BLOCK: usize = 64 * 1024;
const EOF: u32 = u32::MAX;
const LIVE: u32 = 256;

fn number(io: &mut impl Read) -> Result<u32> {
    let mut buf = [0; 4];
    io.read_exact(&mut buf)?;
    Ok(u32::from_be_bytes(buf))
}

fn wait(fds: &mut [libc::pollfd], ms: i32) -> Result<bool> {
    // SAFETY: each pollfd is backed by a live descriptor or disabled with -1.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) };
    if n < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e.into());
        }
    }
    Ok(n > 0)
}

pub(super) fn client(mut io: ClientIo) -> Result<i32> {
    let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut fds = [libc::pollfd { fd: input.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
    let mut buf = vec![0; BLOCK];
    let (mut credit, mut closed) = (true, false);
    loop {
        io.sock.renew();
        let mut n = 0;
        if credit && !closed && wait(&mut fds, 0)? {
            n = input.read(&mut buf)?;
            closed = n == 0;
        }
        let size = if closed { EOF } else { n as u32 };
        io.write_all(&size.to_be_bytes())?;
        io.write_all(&buf[..n])?;
        io.flush()?;
        let status = number(&mut io)?;
        let room = number(&mut io)?;
        ensure!(status <= LIVE && room <= 1, "invalid worker stream response");
        credit = room != 0;
        for sink in [&mut io::stdout() as &mut dyn Write, &mut io::stderr()] {
            let len = number(&mut io)? as usize;
            ensure!(len <= BLOCK, "worker block too large");
            if len > 0 {
                io.read_exact(&mut buf[..len])?;
                sink.write_all(&buf[..len])?;
                sink.flush()?;
            }
        }
        if status != LIVE {
            return Ok(status as i32);
        }
    }
}

fn read_pipe(source: &mut impl Read, fd: &mut libc::pollfd, buf: &mut [u8]) -> Result<usize> {
    if fd.fd < 0 {
        return Ok(0);
    }
    match source.read(buf) {
        Ok(0) => {
            fd.fd = -1;
            Ok(0)
        }
        Ok(n) => Ok(n),
        Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => Ok(0),
        Err(e) => Err(e.into()),
    }
}

// No partial artifacts over a relay. Stage only archive operations, never
// command output, and withhold every byte until the producer has succeeded.
const RELAY_LIMIT: u64 = 8 * 1024 * 1024;

fn pump(mut io: ServerIo, child: &mut Child, archive: bool) -> Result<()> {
    use std::io::Seek;
    let mut staged = archive.then(tempfile::tempfile).transpose()?;
    let mut remaining = None;
    let mut input = child.stdin.take();
    let mut out = child.stdout.take().context("missing worker stdout")?;
    let mut err = child.stderr.take().context("missing worker stderr")?;
    let mut fds = [
        proc::pipe(&out, libc::POLLIN)?,
        proc::pipe(&err, libc::POLLIN)?,
        proc::pipe(input.as_ref().unwrap(), libc::POLLOUT)?,
    ];
    let mut pending = vec![0; BLOCK];
    let mut stdout = vec![0; BLOCK];
    let mut stderr = vec![0; BLOCK];
    let mut range = 0..0;
    let mut closed = false;
    loop {
        ensure!(!crate::signals::stopping(), "worker stopping");
        io.sock.renew();
        let size = number(&mut io)?;
        match size {
            EOF => {
                closed = true;
            }
            0 => (),
            _ => {
                ensure!(!closed && size as usize <= BLOCK && range.is_empty(), "invalid input credit");
                range = 0..size as usize;
                io.read_exact(&mut pending[range.clone()])?;
            }
        }
        let sending = !range.is_empty();
        if closed && !sending {
            input.take();
        }
        fds[2].fd = if sending { input.as_ref().context("worker input closed")?.as_raw_fd() } else { -1 };
        let delay = if remaining.is_some() {
            0
        } else if fds[0].fd < 0 && fds[1].fd < 0 {
            5
        } else {
            60
        };
        wait(&mut fds, delay)?;
        if sending && fds[2].revents != 0 {
            match input.as_mut().unwrap().write(&pending[range.clone()]) {
                Ok(0) => bail!("worker input closed"),
                Ok(n) => range.start += n,
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => (),
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    input.take();
                    range = 0..0;
                    closed = true;
                }
                Err(e) => return Err(e.into()),
            }
        }
        let mut o = read_pipe(&mut out, &mut fds[0], &mut stdout)?;
        let e = read_pipe(&mut err, &mut fds[1], &mut stderr)?;
        let mut status = LIVE;
        if fds[0].fd < 0
            && fds[1].fd < 0
            && let Some(exit) = child.try_wait()?
        {
            status = exit.code().unwrap_or(125) as u32;
        }
        if let Some(file) = &mut staged {
            if o > 0 && file.stream_position()? + o as u64 > RELAY_LIMIT {
                let msg =
                    b"xtd: archive exceeds the 8 MiB private relay limit, use a direct worker or artifact store\n";
                for n in [125u32, 0, 0, msg.len() as u32] {
                    io.write_all(&n.to_be_bytes())?;
                }
                io.write_all(msg)?;
                io.flush()?;
                bail!("oversize relay archive");
            }
            file.write_all(&stdout[..o])?;
            o = 0;
            if status == 0 {
                if remaining.is_none() {
                    remaining = Some(file.stream_position()?);
                    file.rewind()?;
                }
                let left = remaining.as_mut().unwrap();
                o = file.read(&mut stdout)?;
                *left -= o as u64;
                if *left > 0 {
                    status = LIVE;
                }
            }
        }
        io.write_all(&status.to_be_bytes())?;
        io.write_all(&u32::from(range.is_empty() && !closed).to_be_bytes())?;
        for data in [&stdout[..o], &stderr[..e]] {
            io.write_all(&(data.len() as u32).to_be_bytes())?;
            io.write_all(data)?;
        }
        io.flush()?;
        if status != LIVE {
            return Ok(());
        }
    }
}

pub(super) fn serve(io: ServerIo, mut cmd: Command, archive: bool) -> Result<()> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).spawn()?;
    let result = pump(io, &mut child, archive);
    if result.is_err() && child.try_wait()?.is_none() {
        // The native supervisor owns a separate command group. Let it
        // terminate and reap that group before reclaiming the helper.
        // SAFETY: this thread owns the still unreaped helper and its group.
        unsafe {
            libc::killpg(child.id() as i32, libc::SIGTERM);
        }
        let until = Instant::now() + Duration::from_secs(8);
        while child.try_wait()?.is_none() {
            if Instant::now() >= until {
                proc::terminate(&mut child);
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
    }
    result
}
