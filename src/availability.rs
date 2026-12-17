//! Machine owner controls. Only report the reason for waiting. Do not
//! persist input timestamps, battery levels, or details of attached devices.
use anyhow::{Result, ensure};
use serde::Deserialize;

pub fn idle_for<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let value = String::deserialize(d)?;
    crate::duration::parse(&value).map(Some).map_err(serde::de::Error::custom)
}

pub fn validate(idle: Option<u64>, battery: Option<bool>) -> Result<()> {
    ensure!(
        idle.unwrap_or_default() == 0 || cfg!(any(target_os = "linux", target_os = "macos")),
        "idle_for requires macOS or Linux"
    );
    ensure!(
        battery != Some(false) || cfg!(any(target_os = "linux", target_os = "macos")),
        "on_battery = false needs a supported power source"
    );
    Ok(())
}

/// Take one reading per scheduling pass, before acquiring queue locks.
/// Never reuse it across passes or assume that inactivity continued.
#[derive(Clone, Copy, Default)]
pub(crate) struct Console(Option<(std::time::Instant, u64)>);

impl Console {
    pub fn local(cfg: &crate::config::Config) -> Self {
        Self::sample(cfg.targets.values().any(|t| needs_idle(t.hours, t.idle_for)))
    }

    pub fn sample(needed: bool) -> Self {
        if !needed {
            return Self::default();
        }
        let start = std::time::Instant::now();
        Self(idle_seconds().map(|seconds| (start, seconds)))
    }

    pub fn waiting(
        self,
        hours: Option<crate::time::Hours>,
        idle: Option<u64>,
        battery: Option<bool>,
    ) -> Option<&'static str> {
        if hours.is_some_and(|window| window.until(crate::time::now_s()).is_none()) {
            return Some("outside owner hours (UTC)");
        }
        evaluate(idle.unwrap_or_default(), battery == Some(false), mains, || {
            let (start, seconds) = self.0?;
            (start.elapsed() < std::time::Duration::from_secs(1)).then_some(seconds)
        })
    }
}

pub fn needs_idle(hours: Option<crate::time::Hours>, idle: Option<u64>) -> bool {
    idle.is_some_and(|n| n > 0) && hours.is_none_or(|window| window.until(crate::time::now_s()).is_some())
}

fn evaluate(
    minimum: u64,
    ac_only: bool,
    power: impl FnOnce() -> Option<bool>,
    idle: impl FnOnce() -> Option<u64>,
) -> Option<&'static str> {
    if ac_only {
        match power() {
            None => return Some("mains power unconfirmed"),
            Some(false) => return Some("waiting for mains power"),
            Some(true) => (),
        }
    }
    if minimum > 0 {
        match idle() {
            None => return Some("console idle time unavailable"),
            Some(n) if n < minimum => return Some("waiting for idle console"),
            _ => (),
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn idle_seconds() -> Option<u64> {
    type Ref = *const libc::c_void;
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const libc::c_char) -> Ref;
        fn IOServiceGetMatchingService(port: u32, matching: Ref) -> u32;
        fn IORegistryEntryCreateCFProperty(entry: u32, key: Ref, allocator: Ref, options: u32) -> Ref;
        fn IOObjectRelease(object: u32) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(allocator: Ref, text: *const libc::c_char, encoding: u32) -> Ref;
        fn CFGetTypeID(obj: Ref) -> usize;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(number: Ref, kind: isize, out: *mut i64) -> u8;
        fn CFRelease(obj: Ref);
    }
    // Query the system HID driver. A session-specific WindowServer
    // connection may block indefinitely under SSH or in a sandbox.
    // SAFETY: matching is consumed by the lookup. Each retained object
    // is released once. CFNumber type 4 writes a signed 64-bit integer.
    let mut nanos = 0i64;
    unsafe {
        let matching = IOServiceMatching(c"IOHIDSystem".as_ptr());
        if matching.is_null() {
            return None;
        }
        let service = IOServiceGetMatchingService(0, matching);
        if service == 0 {
            return None;
        }
        let key = CFStringCreateWithCString(std::ptr::null(), c"HIDIdleTime".as_ptr(), 0x08000100);
        if key.is_null() {
            IOObjectRelease(service);
            return None;
        }
        let value = IORegistryEntryCreateCFProperty(service, key, std::ptr::null(), 0);
        CFRelease(key);
        IOObjectRelease(service);
        if value.is_null() {
            return None;
        }
        let ok = CFGetTypeID(value) == CFNumberGetTypeID() && CFNumberGetValue(value, 4, &mut nanos) != 0;
        CFRelease(value);
        if !ok {
            return None;
        }
    }
    let seconds = u64::try_from(nanos).ok()? / 1_000_000_000;
    // A sentinel or implausible reading must not open a gate.
    let mut uptime = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: uptime points at one writable timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut uptime) } != 0 {
        return None;
    }
    (seconds <= u64::try_from(uptime.tv_sec).ok()?).then_some(seconds)
}

#[cfg(target_os = "linux")]
fn idle_seconds() -> Option<u64> {
    linux_idle(std::path::Path::new("/usr/bin/busctl"))
}

#[cfg(any(target_os = "linux", test))]
fn linux_idle(program: &std::path::Path) -> Option<u64> {
    use std::{
        process::Command,
        time::{Duration, Instant},
    };
    // The login1 manager reports a system-wide hint. Bracket the boolean
    // with the change timestamp so a transition cannot inherit old idle time.
    let mut command = Command::new(program);
    command.env_clear().env("LC_ALL", "C").current_dir("/").args([
        "--system",
        "--no-pager",
        "get-property",
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        "IdleSinceHintMonotonic",
        "IdleHint",
        "IdleSinceHintMonotonic",
    ]);
    let end = Instant::now() + Duration::from_millis(400);
    let out = crate::proc::output_limited(&mut command, None, Some(end), false, 1024).ok()?;
    if !out.status.success() {
        return None;
    }
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: now points at one writable timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        return None;
    }
    let micros = u64::try_from(now.tv_sec)
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(u64::try_from(now.tv_nsec).ok()? / 1_000)?;
    logind_seconds(std::str::from_utf8(&out.stdout).ok()?, micros)
}

#[cfg(any(target_os = "linux", test))]
fn logind_seconds(output: &str, now_us: u64) -> Option<u64> {
    let mut lines = output.lines();
    let first = lines.next()?;
    let hint = lines.next()?;
    if lines.next()? != first || lines.next().is_some() {
        return None;
    }
    let value = first.strip_prefix("t ")?;
    if !value.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let since = value.parse::<u64>().ok()?;
    match hint {
        "b false" => Some(0),
        "b true" if since > 0 => Some(now_us.checked_sub(since)? / 1_000_000),
        _ => None,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn idle_seconds() -> Option<u64> {
    None
}

#[cfg(target_os = "macos")]
fn mains() -> Option<bool> {
    type Ref = *const libc::c_void;
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> Ref;
        fn IOPSGetProvidingPowerSourceType(snapshot: Ref) -> Ref;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(obj: Ref);
        fn CFStringGetCString(string: Ref, buffer: *mut libc::c_char, size: isize, encoding: u32) -> u8;
    }
    let mut buffer = [0; 32];
    // SAFETY: the snapshot owns the returned string. Copy it into a
    // bounded UTF-8 buffer before releasing the snapshot exactly once.
    unsafe {
        let snapshot = IOPSCopyPowerSourcesInfo();
        if snapshot.is_null() {
            return None;
        }
        let kind = IOPSGetProvidingPowerSourceType(snapshot);
        let ok =
            !kind.is_null() && CFStringGetCString(kind, buffer.as_mut_ptr(), buffer.len() as isize, 0x08000100) != 0;
        CFRelease(snapshot);
        if !ok {
            return None;
        }
        match std::ffi::CStr::from_ptr(buffer.as_ptr()).to_bytes() {
            b"AC Power" => Some(true),
            b"Battery Power" | b"UPS Power" => Some(false),
            _ => None,
        }
    }
}

#[cfg(target_os = "linux")]
fn mains() -> Option<bool> {
    linux_mains(std::path::Path::new("/sys/class/power_supply"))
}

#[cfg(any(target_os = "linux", test))]
fn linux_mains(root: &std::path::Path) -> Option<bool> {
    let mut online = None;
    for supply in std::fs::read_dir(root).ok()? {
        let p = supply.ok()?.path();
        let read = |name: &str| std::fs::read_to_string(p.join(name)).map(|s| s.trim().to_owned());
        match read("scope") {
            Ok(v) if v == "Device" => continue,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return None,
            _ => (),
        }
        match read("type").ok()?.as_str() {
            "Battery" | "UPS" if read("status").ok()?.as_str() == "Discharging" => return Some(false),
            "Mains" => match read("online").ok()?.as_str() {
                "1" => online = Some(true),
                "0" => {
                    online.get_or_insert(false);
                }
                _ => return None,
            },
            _ => (),
        }
    }
    online
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn mains() -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opt_in_only_and_unknown_never_opens_a_gate() {
        assert_eq!(evaluate(0, false, || panic!(), || panic!()), None);
        for value in [None, Some(false)] {
            assert!(evaluate(0, true, || value, || panic!()).is_some());
        }
        for value in [None, Some(0), Some(59)] {
            assert!(evaluate(60, true, || Some(true), || value).is_some());
        }
        assert_eq!(evaluate(60, true, || Some(true), || Some(60)), None);
        assert_eq!(evaluate(10, false, || panic!(), || Some(11)), None);
    }
    #[test]
    fn system_idle_needs_a_consistent_change_time() {
        let now = 61_000_001;
        assert_eq!(logind_seconds("t 1000001\nb true\nt 1000001\n", now), Some(60));
        assert_eq!(logind_seconds("t 1000002\nb true\nt 1000002\n", now), Some(59));
        assert_eq!(logind_seconds("t 1\nb false\nt 1\n", now), Some(0));
        for bad in [
            "t 1\nb true\nt 2\n",
            "t 0\nb true\nt 0\n",
            "t 62000000\nb true\nt 62000000\n",
            "t 1\nb true\n",
            "t 1\nb true\nt 1\nt 1\n",
            "t 1\nb 1\nt 1\n",
            "t +1\nb true\nt +1\n",
        ] {
            assert_eq!(logind_seconds(bad, now), None, "{bad}");
        }
    }

    #[test]
    fn idle_helper_uses_system_bus_and_fails_closed() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let helper = tmp.path().join("busctl");
        assert_eq!(linux_idle(&helper), None);
        let sample = |body: &str| {
            fs::write(&helper,format!(r#"#!/bin/sh
test "$PWD" = / && test -z "$HOME" && test "$LC_ALL" = C || exit 42
test "$*" = "--system --no-pager get-property org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager IdleSinceHintMonotonic IdleHint IdleSinceHintMonotonic" || exit 43
{body}
"#)).unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
            linux_idle(&helper)
        };
        assert_eq!(sample("printf 't 1\\nb false\\nt 1\\n'"), Some(0));
        assert!(sample("printf 't 1\\nb true\\nt 1\\n'").is_some());
        assert_eq!(sample("printf 't 1\\nb true\\nt 1\\n'; exit 1"), None);
        assert_eq!(sample("printf 't 1\\nb true\\nt 1\\n'; exec /bin/sleep 2"), None);
    }

    #[test]
    fn expired_sample_cannot_admit_work() {
        let start = std::time::Instant::now() - std::time::Duration::from_secs(2);
        let old = Console(Some((start, 700)));
        assert_eq!(old.waiting(None, Some(600), None), Some("console idle time unavailable"));
    }

    #[test]
    fn linux_checks_for_external_power_and_system_discharge() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ac = root.join("AC");
        let bat = root.join("BAT");
        assert_eq!(linux_mains(root), None);
        fs::create_dir(&ac).unwrap();
        fs::write(ac.join("type"), "Mains\n").unwrap();
        assert_eq!(linux_mains(root), None);
        fs::write(ac.join("online"), "0").unwrap();
        assert_eq!(linux_mains(root), Some(false));
        fs::write(ac.join("online"), "1\n").unwrap();
        assert_eq!(linux_mains(root), Some(true));
        fs::create_dir(&bat).unwrap();
        fs::write(bat.join("type"), "Battery").unwrap();
        fs::write(bat.join("status"), "Discharging").unwrap();
        assert_eq!(linux_mains(root), Some(false));
        fs::write(bat.join("scope"), "Device").unwrap();
        assert_eq!(linux_mains(root), Some(true));
    }
}
