use anyhow::{Result, bail};

/// Parse "90", "90s", "10m", "2h" or "1h30m" into seconds.
pub fn parse(text: &str) -> Result<u64> {
    let text = text.trim();
    if text.is_empty() {
        bail!("empty duration");
    }
    if let Ok(secs) = text.parse::<u64>() {
        return Ok(secs);
    }
    let mut total = 0u64;
    let mut number = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => bail!("can't read duration {text:?}: use s, m, h or d"),
        };
        if number.is_empty() {
            bail!("can't read duration {text:?}");
        }
        total = number
            .parse::<u64>()?
            .checked_mul(unit)
            .and_then(|n| total.checked_add(n))
            .ok_or_else(|| anyhow::anyhow!("duration too large"))?;
        number.clear();
    }
    if !number.is_empty() {
        bail!("can't read duration {text:?}: a number needs a unit");
    }
    Ok(total)
}

pub fn format(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_units() {
        assert_eq!(parse("90").unwrap(), 90);
        assert_eq!(parse("90s").unwrap(), 90);
        assert_eq!(parse("10m").unwrap(), 600);
        assert_eq!(parse("1h30m").unwrap(), 5400);
        assert!(parse("10x").is_err());
        assert!(parse("1h30").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn formats() {
        assert_eq!(format(5), "5s");
        assert_eq!(format(192), "3m12s");
        assert_eq!(format(7260), "2h01m");
    }
}
