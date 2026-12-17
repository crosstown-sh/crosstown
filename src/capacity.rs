//! A point-in-time reading of the machine on which the work runs.
//! Missing readings remain unknown; they never mean zero pressure.
use std::{
    ffi::CString,
    os::unix::ffi::OsStrExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SlotReading {
    pub slot: u32,
    pub busy: bool,
    pub workspace: Option<String>,
    pub cache_key: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Reading {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_image: Option<crate::worker_vm::Offer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_cached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_queue: Option<crate::worker_queue::Summary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software: Option<crate::software::Inventory>,
    pub sampled_at: u64,
    pub os: String,
    pub arch: String,
    pub cpus: usize,
    pub load_one: Option<f64>,
    pub free_memory_bytes: Option<u64>,
    #[serde(default)]
    pub total_memory_bytes: Option<u64>,
    #[serde(default)]
    pub swap_used_bytes: Option<u64>,
    #[serde(default)]
    pub total_disk_bytes: u64,
    pub memory_pressure: Option<Pressure>,
    pub free_disk_bytes: u64,
    pub slots: Vec<SlotReading>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Pressure {
    MacosLevel(i32),
    LinuxSomeAvg10(f64),
}

#[derive(Default)]
struct Memory {
    free: Option<u64>,
    total: Option<u64>,
    swap_used: Option<u64>,
    pressure: Option<Pressure>,
}

#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc still exposes the Mach host port on supported macOS targets.
fn memory() -> Memory {
    static HOST: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    // SAFETY: each named sysctl receives a buffer matching its type, and
    // host_statistics64 takes its size in integer_t units. Keep just one
    // host port for repeated readings during a long wait.
    unsafe {
        let mut stats = std::mem::zeroed::<libc::vm_statistics64>();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let page = libc::sysconf(libc::_SC_PAGESIZE);
        let host = *HOST.get_or_init(|| libc::mach_host_self());
        let rc = libc::host_statistics64(host, libc::HOST_VM_INFO64, (&raw mut stats).cast(), &mut count);
        let free = (rc == 0 && page > 0).then(|| u64::from(stats.free_count) * page as u64);
        let mut level = 0i32;
        let mut total = 0u64;
        let mut swap = std::mem::zeroed::<libc::xsw_usage>();
        macro_rules! read_value {
            ($name:expr, $v:ident) => {{
                let mut len = std::mem::size_of_val(&$v);
                libc::sysctlbyname($name.as_ptr(), (&raw mut $v).cast(), &mut len, std::ptr::null_mut(), 0) == 0
                    && len == std::mem::size_of_val(&$v)
            }};
        }
        Memory {
            free,
            total: read_value!(c"hw.memsize", total).then_some(total),
            swap_used: read_value!(c"vm.swapusage", swap).then_some(swap.xsu_used),
            pressure: read_value!(c"kern.memorystatus_vm_pressure_level", level).then_some(Pressure::MacosLevel(level)),
        }
    }
}

#[cfg(target_os = "linux")]
fn memory() -> Memory {
    let info = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let bytes = |field: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(field))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    let mut free = bytes("MemAvailable:");
    let mut total = bytes("MemTotal:");
    let mut swap_used = bytes("SwapTotal:").zip(bytes("SwapFree:")).map(|(t, f)| t.saturating_sub(f));
    let mut psi = std::fs::read_to_string("/proc/pressure/memory").ok();
    let root = Path::new("/sys/fs/cgroup");
    if let Ok(cgroup) = std::fs::read_to_string("/proc/self/cgroup")
        && let Some(rel) = cgroup.lines().find_map(|s| s.strip_prefix("0::/"))
        && rel.split('/').all(|part| part != "..")
    {
        let mut dir = root.join(rel.trim_start_matches('/'));
        let mut first = true;
        loop {
            let read = |name| std::fs::read_to_string(dir.join(name)).ok()?.trim().parse::<u64>().ok();
            if first {
                psi = std::fs::read_to_string(dir.join("memory.pressure")).ok().or(psi);
                swap_used = read("memory.swap.current").or(swap_used);
                first = false;
            }
            if let Some(limit) = read("memory.max") {
                total = Some(total.map_or(limit, |t| t.min(limit)));
                if let Some(used) = read("memory.current") {
                    let available = limit.saturating_sub(used);
                    free = Some(free.map_or(available, |f| f.min(available)));
                }
            }
            if dir == root || !dir.pop() {
                break;
            }
        }
    }
    let pressure = psi.and_then(|s| {
        let line = s.lines().find_map(|l| l.strip_prefix("some "))?;
        line.split_whitespace().find_map(|v| v.strip_prefix("avg10="))?.parse().ok()
    });
    Memory { free, total, swap_used, pressure: pressure.map(Pressure::LinuxSomeAvg10) }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn memory() -> Memory {
    Memory::default()
}

pub fn read(path: &Path, slots: Vec<SlotReading>) -> Result<Reading> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut load = 0.0;
    // SAFETY: the path is NUL terminated, both output pointers are writable
    // and we ask for exactly one load value.
    let (disk, total_disk_bytes, has_load) = unsafe {
        let mut stat = std::mem::zeroed::<libc::statvfs>();
        if libc::statvfs(path.as_ptr(), &mut stat) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        (
            (stat.f_bavail as u128 * stat.f_frsize as u128).min(u64::MAX as u128) as u64,
            (stat.f_blocks as u128 * stat.f_frsize as u128).min(u64::MAX as u128) as u64,
            libc::getloadavg(&mut load, 1) == 1,
        )
    };
    let memory = memory();
    Ok(Reading {
        vm_image: None,
        image_cached: None,
        worker_queue: None,
        software: None,
        sampled_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        cpus: std::thread::available_parallelism()?.get(),
        load_one: has_load.then_some(load),
        free_memory_bytes: memory.free,
        total_memory_bytes: memory.total,
        swap_used_bytes: memory.swap_used,
        memory_pressure: memory.pressure,
        total_disk_bytes,
        free_disk_bytes: disk,
        slots,
    })
}
