//! Keep the group leader unreaped for as long as we might signal its group.
use std::io;

pub fn gone(pgid: i32) -> bool {
    // SAFETY: signal zero only checks for existence.
    unsafe { libc::killpg(pgid, 0) != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
}

pub fn exited(pid: i32) -> io::Result<bool> {
    // SAFETY: info is a writable siginfo_t. Only this supervisor waits
    // for this child, and the call deliberately leaves its status pending.
    unsafe {
        let mut info = std::mem::zeroed::<libc::siginfo_t>();
        if libc::waitid(libc::P_PID, pid as _, &mut info, libc::WEXITED | libc::WNOWAIT | libc::WNOHANG) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.si_pid() == pid)
    }
}

/// Peak resident size is the largest reported child RSS, not a sum over
/// parallel processes. Each supervisor handles exactly one command.
pub fn receipt(run: &str, workspace: &str, code: i32) -> io::Result<serde_json::Value> {
    // The supervisor serves just one command. RUSAGE_CHILDREN includes the
    // worker and descendants whose usage was collected by their parents.
    let usage = unsafe {
        let mut usage = std::mem::zeroed::<libc::rusage>();
        if libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) != 0 {
            return Err(io::Error::last_os_error());
        }
        usage
    };
    let micros = |tv: libc::timeval| tv.tv_sec as u64 * 1_000_000 + tv.tv_usec as u64;
    let cpu_us = micros(usage.ru_utime) + micros(usage.ru_stime);
    let peak_bytes = usage.ru_maxrss as u64 * if cfg!(target_os = "macos") { 1 } else { 1024 };
    Ok(
        serde_json::json!({"run":run, "workspace":workspace, "exit":code, "peak_bytes":peak_bytes, "cpu_us":cpu_us, "containment":"process_group","peak_source":"child_rss","cpu_source":"rusage"}),
    )
}
