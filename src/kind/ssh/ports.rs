//! Keep listeners in the session owner, independent of any attachment or
//! persistent SSH control socket. Each accepted connection has one channel.
use super::{Job, Remote};
use crate::proc;
use anyhow::{Context, Result};
use std::{
    io,
    net::{Ipv4Addr, TcpListener},
    os::{fd::OwnedFd, unix::process::CommandExt},
    process::{Child, Stdio},
};

#[derive(Default)]
pub(super) struct Ports {
    listeners: Vec<(TcpListener, u16)>,
    channels: Vec<Child>,
}

impl Ports {
    pub(super) fn bind(job: &Job) -> Result<Self> {
        let mut ports = Self::default();
        if let Some(lease) = job.lease {
            for mapping in &lease.ports {
                let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, mapping.local))
                    .with_context(|| format!("cannot bind session port {}", mapping.local))?;
                socket.set_nonblocking(true)?;
                ports.listeners.push((socket, mapping.remote));
            }
        }
        Ok(ports)
    }

    pub(super) fn poll(&mut self, remote: &Remote, job: &Job) {
        self.channels.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_))));
        for (listener, port) in &self.listeners {
            // Bound concurrent subprocesses and the work per turn, so a
            // busy development server cannot starve cancellation or expiry.
            for _ in 0..4 {
                if self.channels.len() >= 32 {
                    return;
                }
                let (stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        eprintln!("xt: session port unavailable: {e}");
                        break;
                    }
                };
                let spawn = || -> io::Result<Child> {
                    stream.set_nonblocking(false)?;
                    remote
                        .helper_command(&[
                            "port",
                            &remote.work_dir,
                            job.workspace,
                            &job.slot.to_string(),
                            job.id,
                            &port.to_string(),
                        ])
                        .stdin(Stdio::from(OwnedFd::from(stream.try_clone()?)))
                        .stdout(Stdio::from(OwnedFd::from(stream)))
                        .stderr(Stdio::null())
                        .process_group(0)
                        .spawn()
                };
                match spawn() {
                    Ok(child) => self.channels.push(child),
                    Err(e) => eprintln!("xt: cannot connect to session port {port}: {e}"),
                }
            }
        }
    }
}

impl Drop for Ports {
    fn drop(&mut self) {
        self.listeners.clear();
        for child in &mut self.channels {
            proc::stop_group(child, libc::SIGKILL);
        }
    }
}
