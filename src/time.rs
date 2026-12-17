use std::time::{SystemTime, UNIX_EPOCH};

fn clock(text: &str) -> anyhow::Result<u64> {
    use anyhow::{Context, ensure};
    let (h, m) = text.split_once(':').context("hours uses HH:MM-HH:MM UTC")?;
    ensure!(h.len() == 2 && m.len() == 2 && h.bytes().chain(m.bytes()).all(|v| v.is_ascii_digit()), "invalid hours");
    let (h, m) = (h.parse::<u64>()?, m.parse::<u64>()?);
    ensure!(h < 24 && m < 60, "invalid hours");
    Ok(3600 * h + 60 * m)
}

/// Daily half-open interval. Store duration so overnight windows use the
/// same arithmetic as daytime windows. An absent setting means all day.
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct Hours {
    start: u64,
    pub length: u64,
}

impl TryFrom<String> for Hours {
    type Error = anyhow::Error;
    fn try_from(value: String) -> anyhow::Result<Self> {
        Self::parse(&value)
    }
}

impl Hours {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        use anyhow::{Context, ensure};
        let (start, end) = value.split_once('-').context("hours uses HH:MM-HH:MM UTC")?;
        let (start, end) = (clock(start)?, clock(end)?);
        let length = (end + 86400 - start) % 86400;
        ensure!(length > 0, "hours must have different start and end times");
        Ok(Self { start, length })
    }

    pub fn until(self, now: u64) -> Option<u64> {
        let elapsed = (now % 86400 + 86400 - self.start) % 86400;
        (elapsed < self.length).then(|| now.saturating_add(self.length - elapsed))
    }
}

pub fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

pub fn now_s() -> u64 {
    now_us() / 1_000_000
}

/// (year, month, day, hour, minute, second) in UTC.
pub fn civil(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, (rem / 3600) as u32, ((rem % 3600) / 60) as u32, (rem % 60) as u32)
}

/// "2026-12"
pub fn month(secs: u64) -> String {
    let (y, mo, ..) = civil(secs);
    format!("{y:04}-{mo:02}")
}

/// A run id that sorts by time: "261201-182005-ab12cd34". The caller reserves
/// it (State::reserve_run), so a collision is retried, never shared.
pub fn run_id() -> String {
    use ring::rand::SecureRandom;
    let (y, mo, d, h, mi, s) = civil(now_s());
    let mut r = [0u8; 4];
    if ring::rand::SystemRandom::new().fill(&mut r).is_err() {
        r = ((now_us() as u32) ^ std::process::id().rotate_left(16)).to_le_bytes();
    }
    format!("{:02}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{:08x}", y % 100, u32::from_le_bytes(r))
}

/// 16 random hex characters, for markers a command can't guess.
pub fn nonce() -> String {
    use ring::rand::SecureRandom;
    let mut r = [0u8; 8];
    if ring::rand::SystemRandom::new().fill(&mut r).is_err() {
        r = (now_us() ^ u64::from(std::process::id()).rotate_left(32)).to_le_bytes();
    }
    r.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(1_796_143_690), (2026, 12, 1, 16, 48, 10));
        assert_eq!(month(951_782_400), "2000-02");
        assert_eq!(civil(951_868_799), (2000, 2, 29, 23, 59, 59));
    }

    #[test]
    fn run_ids_have_a_fixed_shape() {
        let id = run_id();
        assert_eq!(id.len(), 22, "{id}");
        assert_eq!(&id[6..7], "-");
        assert_eq!(&id[13..14], "-");
    }

    #[test]
    fn run_ids_made_in_the_same_second_differ() {
        let ids: std::collections::HashSet<String> = (0..2000).map(|_| run_id()).collect();
        assert_eq!(ids.len(), 2000);
    }
}
