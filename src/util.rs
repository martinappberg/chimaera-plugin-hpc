//! Small pure helpers: dates from epoch milliseconds, plain durations and
//! ages, Slurm's time formats, shell quoting and text bounds.

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `YYYY-MM-DD` (UTC) of `ms`.
pub fn date(ms: u64) -> String {
    let (y, m, d) = civil((ms / 86_400_000) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A Slurm timestamp (`2026-12-09T14:20:00`, the cluster's own clock) as a
/// person reads it: `2:20 pm`, with the day when it is not `today`
/// (`YYYY-MM-DD`). None for `N/A`, `Unknown` and anything else.
pub fn slurm_clock(stamp: &str, today: &str) -> Option<String> {
    let (day, time) = stamp.trim().split_once('T')?;
    let mut t = time.split(':');
    let h: u32 = t.next()?.parse().ok()?;
    let m: u32 = t.next()?.parse().ok()?;
    if h > 23 || m > 59 || day.len() != 10 {
        return None;
    }
    let (hh, half) = match h {
        0 => (12, "am"),
        1..=11 => (h, "am"),
        12 => (12, "pm"),
        _ => (h - 12, "pm"),
    };
    let clock = format!("{hh}:{m:02} {half}");
    if day == today {
        return Some(clock);
    }
    let mut p = day.split('-');
    let _y = p.next()?;
    let mon: usize = p.next()?.parse().ok()?;
    let d: u32 = p.next()?.parse().ok()?;
    let name = MONTHS.get(mon.checked_sub(1)?)?;
    Some(format!("{name} {d}, {clock}"))
}

/// A duration in seconds, plainly: `45 s`, `12 min`, `2 h 10 min`,
/// `3 d 4 h`.
pub fn duration(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    if d > 0 {
        if h > 0 {
            format!("{d} d {h} h")
        } else {
            format!("{d} d")
        }
    } else if secs >= 3600 {
        if m > 0 {
            format!("{} h {m} min", secs / 3600)
        } else {
            format!("{} h", secs / 3600)
        }
    } else if secs >= 60 {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

/// How long ago `then` was, at `now` (both ms): `just now`, `40 s ago`,
/// `3 min ago`, `2 h ago`, `3 days ago`.
pub fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then) / 1000;
    if s < 5 {
        "just now".into()
    } else if s < 60 {
        format!("{s} s ago")
    } else if s < 3600 {
        format!("{} min ago", s / 60)
    } else if s < 172_800 {
        format!("{} h ago", s / 3600)
    } else {
        format!("{} days ago", s / 86_400)
    }
}

/// A Slurm duration: `D-HH:MM:SS`, `HH:MM:SS`, `MM:SS`, `MM:SS.mmm` (the
/// fraction is dropped). None for `UNLIMITED`, `NOT_SET`, `INVALID`, empty.
pub fn slurm_secs(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() || !t.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    let (days, rest) = match t.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, t),
    };
    let rest = rest.split('.').next()?;
    let parts: Vec<u64> = rest
        .split(':')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<_>>()?;
    let hms = match parts.as_slice() {
        [h, m, s] => h * 3600 + m * 60 + s,
        [m, s] => m * 60 + s,
        [s] if days > 0 => s * 3600,
        [s] => *s,
        _ => return None,
    };
    Some(days * 86_400 + hms)
}

/// `s` as one POSIX shell word (single quotes; a quote inside becomes
/// `'\''`). Also safe for csh and tcsh as long as `s` has no newline,
/// which callers keep out.
pub fn sq(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./_-".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// At most `max` bytes of `s`, cut at a character boundary.
pub fn clip(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The note text as kept and compared: no trailing whitespace at the end,
/// `\r\n` as `\n`.
pub fn norm(s: &str) -> String {
    s.replace("\r\n", "\n").trim_end().to_string()
}

/// A short stable fingerprint (FNV-1a, hex) for change detection.
pub fn fingerprint(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_from_epoch_ms() {
        assert_eq!(date(0), "1970-01-01");
        // 2026-12-09T13:00:00Z
        assert_eq!(date(1_796_821_200_000), "2026-12-09");
        assert_eq!(date(951_782_400_000), "2000-02-29");
    }

    #[test]
    fn slurm_clock_reads_like_a_person() {
        assert_eq!(
            slurm_clock("2026-12-09T14:20:00", "2026-12-09").as_deref(),
            Some("2:20 pm")
        );
        assert_eq!(
            slurm_clock("2026-12-10T00:05:00", "2026-12-09").as_deref(),
            Some("Dec 10, 12:05 am")
        );
        assert_eq!(
            slurm_clock("2026-12-09T12:00:00", "2026-12-09").as_deref(),
            Some("12:00 pm")
        );
        assert_eq!(slurm_clock("N/A", "2026-12-09"), None);
        assert_eq!(slurm_clock("Unknown", "2026-12-09"), None);
    }

    #[test]
    fn durations_and_ages() {
        assert_eq!(duration(45), "45 s");
        assert_eq!(duration(600), "10 min");
        assert_eq!(duration(7800), "2 h 10 min");
        assert_eq!(duration(7200), "2 h");
        assert_eq!(duration(93_600), "1 d 2 h");
        assert_eq!(ago(100_000, 98_000), "just now");
        assert_eq!(ago(100_000, 60_000), "40 s ago");
        assert_eq!(ago(1_000_000, 800_000), "3 min ago");
        assert_eq!(ago(10_000_000, 0), "2 h ago");
        assert_eq!(ago(400_000_000, 0), "4 days ago");
    }

    #[test]
    fn slurm_durations() {
        assert_eq!(slurm_secs("2:10:00"), Some(7800));
        assert_eq!(slurm_secs("1-02:00:00"), Some(93_600));
        assert_eq!(slurm_secs("45:00"), Some(2700));
        assert_eq!(slurm_secs("01:02.345"), Some(62));
        assert_eq!(slurm_secs("00:00:00"), Some(0));
        assert_eq!(slurm_secs("UNLIMITED"), None);
        assert_eq!(slurm_secs("NOT_SET"), None);
        assert_eq!(slurm_secs(""), None);
    }

    #[test]
    fn quoting() {
        assert_eq!(sq("alpha"), "alpha");
        assert_eq!(sq("a b"), "'a b'");
        assert_eq!(sq("it's"), r"'it'\''s'");
        assert_eq!(sq(""), "''");
        assert_eq!(sq("$(rm -rf ~)"), "'$(rm -rf ~)'");
    }

    #[test]
    fn clipping_keeps_characters_whole() {
        assert_eq!(clip("héllo", 2), "h");
        assert_eq!(clip("abc", 10), "abc");
        assert_eq!(norm("a\r\nb  \n\n"), "a\nb");
    }
}
