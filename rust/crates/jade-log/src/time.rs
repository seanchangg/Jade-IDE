//! Dates without a date crate: local date text for a page, and the UTC
//! timestamps that Claude Code writes in a transcript.

use std::time::{SystemTime, UNIX_EPOCH};

/// Unix seconds now.
pub fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A local wall-clock time and its offset from UTC in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Local {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub gmtoff: i64,
}

/// `epoch` in the time zone of this machine.
pub fn local(epoch: i64) -> Local {
    let t = epoch as libc::time_t;
    // SAFETY: `localtime_r` writes only into `tm`, which is a valid, zeroed
    // struct, and reads only `t`.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    Local {
        year: tm.tm_year + 1900,
        month: (tm.tm_mon + 1) as u32,
        day: tm.tm_mday as u32,
        hour: tm.tm_hour as u32,
        minute: tm.tm_min as u32,
        second: tm.tm_sec as u32,
        gmtoff: tm.tm_gmtoff as i64,
    }
}

/// `2026-11-16`: the local date, the key of a day page.
pub fn local_date(epoch: i64) -> String {
    let l = local(epoch);
    format!("{:04}-{:02}-{:02}", l.year, l.month, l.day)
}

/// `2026-11-16T14:03:09-08:00`: the form that a Notion date property takes.
pub fn iso_local(epoch: i64) -> String {
    let l = local(epoch);
    let sign = if l.gmtoff < 0 { '-' } else { '+' };
    let off = l.gmtoff.abs();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}:{:02}",
        l.year,
        l.month,
        l.day,
        l.hour,
        l.minute,
        l.second,
        sign,
        off / 3600,
        (off % 3600) / 60
    )
}

/// Unix seconds of a UTC timestamp such as `2026-11-16T05:12:33.123Z`.
/// Fractions of a second are dropped. `None` for any other shape.
pub fn parse_iso_utc(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' {
        return None;
    }
    if b[16] != b':' || !s.ends_with('Z') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    Some(days_from_civil(y, m, d) * 86_400 + h * 3600 + mi * 60 + sec)
}

/// Days from 1970-01-01 to the given civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `4m`, `1h 12m`: a duration for a page body.
pub fn span(seconds: i64) -> String {
    let s = seconds.max(0);
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        _ => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_transcript_timestamps() {
        assert_eq!(parse_iso_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_utc("2026-11-16T05:12:33.123Z"), Some(1_794_805_953));
        assert_eq!(parse_iso_utc("2026-11-16 05:12:33"), None);
        assert_eq!(parse_iso_utc(""), None);
    }

    #[test]
    fn iso_local_round_trips_through_the_offset() {
        let epoch = 1_794_719_553;
        let l = local(epoch);
        let utc = days_from_civil(l.year as i64, l.month as i64, l.day as i64) * 86_400
            + (l.hour * 3600 + l.minute * 60 + l.second) as i64
            - l.gmtoff;
        assert_eq!(utc, epoch);
        assert_eq!(iso_local(epoch).len(), 25);
    }

    #[test]
    fn spans_read_naturally() {
        assert_eq!(span(42), "42s");
        assert_eq!(span(240), "4m");
        assert_eq!(span(4320), "1h 12m");
    }
}
