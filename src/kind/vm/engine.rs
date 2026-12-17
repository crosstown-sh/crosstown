//! An owner-selected QEMU binary, a single anonymous raw disk, one
//! virtio port. The client, never a job, constructs the device list.
use crate::{config::Target, proc};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io::{Read, Seek, Write},
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
        process::CommandExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
    time::Instant,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Engine {
    pub(super) engine: String,
    client: String,
    images: Vec<Image>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Image {
    pub id: String,
    disk: String,
    pub disk_bytes: u64,
    pub cpus: u32,
    pub memory_mib: u32,
}

impl Image {
    fn source(&self) -> Result<File> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.disk)
            .context("cannot open the pinned VM image")?;
        let meta = f.metadata()?;
        ensure!(meta.is_file() && meta.len() == self.disk_bytes, "VM disk size or type changed");
        Ok(f)
    }

    // Hash exactly the bytes we are going to boot. The original file is
    // never opened writable and its path is never given to the VMM.
    pub fn copy_verified(&self, mut dest: Option<&mut File>, deadline: Option<Instant>) -> Result<()> {
        let mut source = self.source()?;
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buf = vec![0; 1 << 20];
        let mut left = self.disk_bytes;
        while left > 0 {
            proc::check(deadline)?;
            let n = left.min(buf.len() as u64) as usize;
            source.read_exact(&mut buf[..n])?;
            digest.update(&buf[..n]);
            if let Some(file) = dest.as_mut() {
                file.write_all(&buf[..n])?;
            }
            left -= n as u64;
        }
        ensure!(
            source.read(&mut buf[..1])? == 0
                && format!("sha256:{}", crate::identity::hex(digest.finish().as_ref())) == self.id,
            "VM image digest mismatch"
        );
        if let Some(file) = dest {
            file.rewind()?;
        }
        Ok(())
    }
}

impl Engine {
    pub(crate) fn validate(&self) -> Result<()> {
        let absolute = |p: &str| Path::new(p).is_absolute() && !p.contains(char::is_control);
        ensure!(self.engine == "qemu-kvm", "unsupported VM engine");
        ensure!(absolute(&self.client), "VM client must be an absolute path");
        ensure!(!self.images.is_empty(), "provide at least one pinned VM image");
        let mut seen = BTreeSet::new();
        for img in &self.images {
            ensure!(
                absolute(&img.disk) && crate::worker_container::valid_image(&img.id) && seen.insert(&img.id),
                "VM images need a unique sha256: digest and absolute disk path"
            );
            validate_shape(img.cpus, img.memory_mib, img.disk_bytes)?;
        }
        Ok(())
    }

    pub(super) fn image(&self, t: &Target) -> Result<&Image> {
        self.lookup(t.image.as_deref().context("missing VM image")?)
    }

    pub(super) fn lookup(&self, id: &str) -> Result<&Image> {
        self.images.iter().find(|i| i.id == id).context("select a VM image approved by this provider")
    }

    pub(crate) fn check_lending(&self, policy: crate::worker_queue::Lending, slots: u32) -> Result<()> {
        for image in &self.images {
            policy.fits(slots, super::worker::Offer::from_image(self, image).resources())?;
        }
        Ok(())
    }

    pub(crate) fn check_all(&self) -> Result<()> {
        self.validate()?;
        for image in &self.images {
            self.probe(image)?;
        }
        Ok(())
    }

    pub(super) fn probe(&self, image: &Image) -> Result<()> {
        ensure!(cfg!(all(target_os = "linux", target_arch = "x86_64")), "qemu-kvm requires an x86-64 Linux host");
        let meta = std::fs::metadata(&self.client).context("missing QEMU client")?;
        ensure!(meta.is_file() && meta.permissions().mode() & 0o111 != 0, "QEMU client is not executable");
        ensure!(meta.permissions().mode() & 0o6000 == 0, "QEMU cannot run setuid or setgid");
        OpenOptions::new().read(true).write(true).open("/dev/kvm").context("KVM unavailable or not permitted")?;
        image.source()?;
        Ok(())
    }

    pub(super) fn command(&self, image: &Image, fd: i32) -> Command {
        let mut cmd = Command::new(&self.client);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/var/empty")
            .current_dir("/")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .args([
                "-no-user-config",
                "-nodefaults",
                "-no-reboot",
                "-machine",
                "q35",
                "-accel",
                "kvm",
                "-cpu",
                "host",
                "-m",
                &image.memory_mib.to_string(),
                "-smp",
                &image.cpus.to_string(),
                "-display",
                "none",
                "-nic",
                "none",
                "-monitor",
                "none",
                "-serial",
                "none",
                "-parallel",
                "none",
                "-add-fd",
                &format!("fd={fd},set=1"),
                "-drive",
                "file=/dev/fdset/1,format=raw,if=virtio",
                "-device",
                "virtio-serial-pci",
                "-chardev",
                "stdio,id=xt,signal=off",
                "-device",
                "virtserialport,chardev=xt,name=org.crosstown.job.1",
            ]);
        cmd
    }

    pub(super) fn boot(&self, image: &Image, disk: File, background: bool) -> Result<Guest> {
        self.probe(image)?;
        let fd = disk.as_raw_fd();
        ensure!(fd >= 3, "VM disk cannot overlap standard streams");
        let mut cmd = self.command(image, fd);
        #[cfg(not(target_os = "linux"))]
        ensure!(!background, "lending requires the installed Linux worker");
        #[cfg(target_os = "linux")]
        {
            let parent = std::process::id();
            // SAFETY: only syscalls on the child side of fork. Set the
            // parent-death signal before checking for a lost parent.
            unsafe {
                cmd.pre_exec(move || {
                    // Set the priority before QEMU creates vCPU and I/O threads.
                    // Lent jobs leave foreground headroom throughout their life.
                    if (background && libc::setpriority(libc::PRIO_PROCESS, 0, 19) != 0)
                        || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                        || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0
                        || libc::fcntl(fd, libc::F_SETFD, 0) < 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::getppid() as u32 != parent {
                        return Err(std::io::Error::from_raw_os_error(libc::ECHILD));
                    }
                    Ok(())
                });
            }
        }
        Ok(Guest(cmd.spawn().context("cannot start the VM engine")?))
    }
}

// Keep ownership until even a failing or cancelled exchange has stopped
// the foreground hypervisor. There is no detached VM or reusable PID.
pub(super) struct Guest(pub Child);
impl Guest {
    pub fn stop(&mut self) -> Result<()> {
        if self.0.try_wait()?.is_none() {
            self.0.kill()?;
            self.0.wait()?;
        }
        Ok(())
    }
}
impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub(super) fn validate_shape(cpus: u32, memory_mib: u32, disk_bytes: u64) -> Result<()> {
    ensure!(
        disk_bytes > 0 && disk_bytes.is_multiple_of(512) && disk_bytes <= i64::MAX as u64,
        "raw VM disk length must be a positive multiple of 512"
    );
    ensure!((1..=1024).contains(&cpus) && memory_mib >= 128, "invalid VM CPU or memory size");
    Ok(())
}
