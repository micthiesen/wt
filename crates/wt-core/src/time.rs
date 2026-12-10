/// Parse ISO timestamps emitted by wt and a bounded set of explicitly-zoned
/// legacy timestamps into Unix milliseconds. Zone-less forms are treated as
/// UTC for deterministic cross-host behavior; locale-dependent local times
/// are rejected. Fractional seconds are truncated to milliseconds.
pub fn parse_iso_millis(input: &str) -> Option<i64> {
    parse_iso_form(input).or_else(|| parse_explicit_zone_legacy(input))
}

fn parse_iso_form(input: &str) -> Option<i64> {
    let bytes = input.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = number(&bytes[0..4])? as i64;
    let month = number(&bytes[5..7])? as i64;
    let day = number(&bytes[8..10])? as i64;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if bytes.len() == 10 {
        return Some(days * 86_400_000);
    }
    if !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes.len() < 19
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let hour = number(&bytes[11..13])? as i64;
    let minute = number(&bytes[14..16])? as i64;
    let second = number(&bytes[17..19])? as i64;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut pos = 19;
    let mut millis = 0;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if start == pos {
            return None;
        }
        let digits = &bytes[start..pos];
        for i in 0..3 {
            millis *= 10;
            if let Some(digit) = digits.get(i) {
                millis += (digit - b'0') as i64;
            }
        }
    }
    let offset_minutes = match bytes.get(pos) {
        None => 0,
        Some(b'Z' | b'z') if pos + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) if pos + 6 == bytes.len() && bytes[pos + 3] == b':' => {
            let h = number(&bytes[pos + 1..pos + 3])? as i64;
            let m = number(&bytes[pos + 4..pos + 6])? as i64;
            if h > 23 || m > 59 {
                return None;
            }
            let value = h * 60 + m;
            if *sign == b'+' { value } else { -value }
        }
        _ => return None,
    };
    Some(
        days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1000 + millis
            - offset_minutes * 60_000,
    )
}

/// Accept the common explicit-zone date strings that JavaScript's Date.parse
/// accepts in pre-existing records, without inheriting machine locale or TZ.
fn parse_explicit_zone_legacy(input: &str) -> Option<i64> {
    let tokens = input.split_whitespace().collect::<Vec<_>>();
    let tokens = if tokens.len() == 6 && tokens[0].ends_with(',') {
        &tokens[1..]
    } else {
        &tokens[..]
    };
    if tokens.len() != 5 {
        return None;
    }

    let (month, day) = if let Some(month) = month_number(tokens[0]) {
        (month, tokens[1].trim_end_matches(','))
    } else {
        (month_number(tokens[1])?, tokens[0].trim_end_matches(','))
    };
    let day = parse_decimal(day)? as i64;
    let year = parse_decimal(tokens[2])? as i64;
    if day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let (hour, minute, second, millis) = parse_legacy_clock(tokens[3])?;
    let offset_minutes = parse_explicit_zone(tokens[4])?;
    let days = days_from_civil(year, month, day);
    Some(
        days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1000 + millis
            - offset_minutes * 60_000,
    )
}

fn month_number(month: &str) -> Option<i64> {
    let month = month.trim_end_matches(',');
    [
        ("jan", "january"),
        ("feb", "february"),
        ("mar", "march"),
        ("apr", "april"),
        ("may", "may"),
        ("jun", "june"),
        ("jul", "july"),
        ("aug", "august"),
        ("sep", "september"),
        ("oct", "october"),
        ("nov", "november"),
        ("dec", "december"),
    ]
    .iter()
    .position(|(short, long)| month.eq_ignore_ascii_case(short) || month.eq_ignore_ascii_case(long))
    .map(|i| i as i64 + 1)
}

fn parse_decimal(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn parse_legacy_clock(value: &str) -> Option<(i64, i64, i64, i64)> {
    let mut parts = value.split(':');
    let hour = parse_decimal(parts.next()?)? as i64;
    let minute = parse_decimal(parts.next()?)? as i64;
    let seconds = parts.next().unwrap_or("0");
    if parts.next().is_some() {
        return None;
    }
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let second = parse_decimal(seconds)? as i64;
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut millis = 0;
    for i in 0..3 {
        millis *= 10;
        if let Some(digit) = fraction.as_bytes().get(i) {
            millis += (digit - b'0') as i64;
        }
    }
    (hour <= 23 && minute <= 59 && second <= 59).then_some((hour, minute, second, millis))
}

fn parse_explicit_zone(zone: &str) -> Option<i64> {
    if zone.eq_ignore_ascii_case("utc")
        || zone.eq_ignore_ascii_case("gmt")
        || zone.eq_ignore_ascii_case("z")
    {
        return Some(0);
    }
    let bytes = zone.as_bytes();
    if !(bytes.len() == 5 || (bytes.len() == 6 && bytes[3] == b':'))
        || !matches!(bytes[0], b'+' | b'-')
    {
        return None;
    }
    let (hours, minutes) = if bytes.len() == 5 {
        (number(&bytes[1..3])?, number(&bytes[3..5])?)
    } else {
        (number(&bytes[1..3])?, number(&bytes[4..6])?)
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    let offset = (hours as i64) * 60 + minutes as i64;
    Some(if bytes[0] == b'-' { -offset } else { offset })
}

fn number(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    bytes.iter().try_fold(0u32, |n, digit| {
        n.checked_mul(10)?.checked_add((digit - b'0') as u32)
    })
}

pub(crate) fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Days from 1970-01-01 (Howard Hinnant's proleptic Gregorian conversion).
pub(crate) fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * adjusted_month + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A local time of day as wt shows it to a person: 12-hour, zero-padded so
/// times line up in a column, with no space before the meridiem: `02:29PM`.
/// Machine formats (ISO stamps,
/// logs, typed-back arguments) stay 24-hour and do not use this.
pub fn clock_time(hour: impl Into<i64>, minute: impl Into<i64>) -> String {
    let (hour, half) = twelve_hour(hour.into());
    format!("{hour:02}:{:02}{half}", minute.into())
}

/// [`clock_time`] with seconds, `02:29:07PM`.
pub fn clock_time_seconds(
    hour: impl Into<i64>,
    minute: impl Into<i64>,
    second: impl Into<i64>,
) -> String {
    let (hour, half) = twelve_hour(hour.into());
    format!("{hour:02}:{:02}:{:02}{half}", minute.into(), second.into())
}

fn twelve_hour(hour: i64) -> (i64, &'static str) {
    let hour = hour.rem_euclid(24);
    let half = if hour < 12 { "AM" } else { "PM" };
    (if hour % 12 == 0 { 12 } else { hour % 12 }, half)
}

// Durations have three readings, each with one style everywhere wt prints
// it. All are compact (no spaces, no padding) and floor rather than round,
// so a figure never claims more time than has passed or remains.

/// How long ago something happened, in its one coarsest unit: `42s`, `5m`,
/// `3h`, `2d`, then weeks from 14 days (`6w`). Callers add "ago" when
/// the sentence needs it. Negative input reads `0s`.
pub fn age(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h", seconds / 3600),
        86_400..1_209_600 => format!("{}d", seconds / 86_400),
        _ => format!("{}w", seconds / 604_800),
    }
}

/// Time left until something, in its two coarsest non-zero units with
/// minutes the finest: `5m`, `2h`, `2h5m`, `1d`, `1d13h`, as Claude Code's
/// status line prints its resets. Under a minute reads `<1m`: countdowns
/// are drawn from snapshots that do not redraw every second.
pub fn countdown(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    let (days, hours, minutes) = (
        seconds / 86_400,
        seconds % 86_400 / 3600,
        seconds % 3600 / 60,
    );
    match (days, hours, minutes) {
        (1.., 0, _) => format!("{days}d"),
        (1.., _, _) => format!("{days}d{hours}h"),
        (0, 1.., 0) => format!("{hours}h"),
        (0, 1.., _) => format!("{hours}h{minutes}m"),
        (0, 0, 0) => "<1m".to_owned(),
        _ => format!("{minutes}m"),
    }
}

/// How long something took or has run, in its two coarsest non-zero units
/// with seconds the finest: `42s`, `12m`, `12m30s`, `2h5m`, `1d3h`. Under a
/// second reads in milliseconds (`350ms`).
pub fn elapsed(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let seconds = ms / 1000;
    let units = [
        (seconds / 86_400, 'd'),
        (seconds % 86_400 / 3600, 'h'),
        (seconds % 3600 / 60, 'm'),
        (seconds % 60, 's'),
    ];
    let first = units.iter().position(|(n, _)| *n > 0).unwrap_or(3);
    let mut text = format!("{}{}", units[first].0, units[first].1);
    if let Some((n, unit)) = units.get(first + 1).filter(|(n, _)| *n > 0) {
        text.push_str(&format!("{n}{unit}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_in_one_style_each() {
        const S: i64 = 1000;
        const M: i64 = 60 * S;
        const H: i64 = 60 * M;
        const D: i64 = 24 * H;
        for (ms, expected) in [
            (-5 * S, "0s"),
            (999, "0s"),
            (42 * S, "42s"),
            (5 * M + 59 * S, "5m"),
            (3 * H + 59 * M, "3h"),
            (D, "1d"),
            (13 * D + 23 * H, "13d"),
            (14 * D, "2w"),
            (45 * D, "6w"),
        ] {
            assert_eq!(age(ms), expected, "age({ms})");
        }
        for (ms, expected) in [
            (-S, "<1m"),
            (59 * S, "<1m"),
            (5 * M + 30 * S, "5m"),
            (2 * H, "2h"),
            (2 * H + 5 * M, "2h5m"),
            (D, "1d"),
            (D + 13 * H + 59 * M, "1d13h"),
            (6 * D + 23 * H, "6d23h"),
        ] {
            assert_eq!(countdown(ms), expected, "countdown({ms})");
        }
        for (ms, expected) in [
            (0, "0ms"),
            (350, "350ms"),
            (4_200, "4s"),
            (12 * M, "12m"),
            (12 * M + 30 * S, "12m30s"),
            (2 * H + 5 * M + 9 * S, "2h5m"),
            (2 * H + 9 * S, "2h"),
            (D + 3 * H + 5 * M, "1d3h"),
        ] {
            assert_eq!(elapsed(ms), expected, "elapsed({ms})");
        }
    }

    #[test]
    fn clock_time_is_padded_twelve_hour() {
        assert_eq!(clock_time(0, 0), "12:00AM");
        assert_eq!(clock_time(0_u8, 5_u8), "12:05AM");
        assert_eq!(clock_time(9, 30), "09:30AM");
        assert_eq!(clock_time(12, 0), "12:00PM");
        assert_eq!(clock_time(14, 29), "02:29PM");
        assert_eq!(clock_time(23, 59), "11:59PM");
        assert_eq!(clock_time_seconds(14, 29, 7), "02:29:07PM");
        assert_eq!(clock_time_seconds(0, 0, 0), "12:00:00AM");
    }

    #[test]
    fn parses_dates_offsets_and_millisecond_fractions() {
        assert_eq!(parse_iso_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_millis("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(
            parse_iso_millis("2026-08-20T12:00:00.125Z"),
            Some(1_787_227_200_125)
        );
        assert_eq!(parse_iso_millis("1970-01-02"), Some(86_400_000));
    }

    /// Every field lands where it belongs: a wrong unit or sign moves a
    /// stored stamp by hours or days.
    #[test]
    fn every_field_and_offset_sign_counts() {
        // 2024-02-29T23:59:59.999Z: a leap day and the last instant of it.
        assert_eq!(
            parse_iso_millis("2024-02-29T23:59:59.999Z"),
            Some(1_709_251_199_999)
        );
        assert_eq!(
            parse_iso_millis("2026-12-31T00:00:00Z"),
            Some(1_798_675_200_000)
        );
        assert_eq!(
            parse_iso_millis("2026-12-31T00:00:00"),
            Some(1_798_675_200_000)
        );
        let instant = Some(1_791_474_137_250); // 2026-10-08T15:42:17.250Z
        for written in [
            "2026-10-08T15:42:17.250Z",
            "2026-10-08t15:42:17.25z",
            "2026-10-08 15:42:17.2509Z",
            "2026-10-08T15:42:17.250",
            "2026-10-08T15:42:17.25",
            "2026-10-08T21:12:17.250+05:30",
            "2026-10-08T08:42:17.250-07:00",
            "2026-10-09T15:41:17.250+23:59",
        ] {
            assert_eq!(parse_iso_millis(written), instant, "{written}");
        }
    }

    #[test]
    fn month_lengths_follow_the_gregorian_calendar() {
        for valid in ["2024-02-29", "2000-02-29", "2026-04-30", "2026-01-31"] {
            assert!(parse_iso_millis(valid).is_some(), "{valid}");
        }
        for invalid in [
            "2025-02-29",
            "2100-02-29",
            "2026-02-29",
            "2026-04-31",
            "2026-06-31",
            "2026-09-31",
            "2026-11-31",
        ] {
            assert_eq!(parse_iso_millis(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn rejects_malformed_iso_shapes() {
        for input in [
            "2026/10/08",
            "2026-10/08",
            "2026/10-08",
            "2026-00-08",
            "2026-13-08",
            "2026-10-00",
            "2026-10-32",
            "2026-0:-08",
            "2026-10-08X15:42:17Z",
            "2026-10-08T15",
            "2026-10-08T15:42",
            "2026-10-08T15-42:17Z",
            "2026-10-08T15:42-17Z",
            "2026-10-08T24:00:00Z",
            "2026-10-08T15:60:00Z",
            "2026-10-08T15:42:60Z",
            "2026-10-08T15:42:17.Z",
            "2026-10-08T15:42:17Zjunk",
            "2026-10-08T15:42:17+01:00junk",
            "2026-10-08T15:42:17+01x00",
            "2026-10-08T15:42:17+0100",
            "2026-10-08T15:42:17+24:00",
            "2026-10-08T15:42:17+00:60",
            "2026-10-08T15:42:17 UTC",
        ] {
            assert_eq!(parse_iso_millis(input), None, "{input}");
        }
    }

    #[test]
    fn legacy_forms_keep_every_clock_field_and_reject_strays() {
        let instant = parse_iso_millis("2026-10-08T15:42:17.250Z");
        for written in [
            "October 8, 2026 15:42:17.250 UTC",
            "Thu, 8 Oct 2026 15:42:17.250 GMT",
            "8 October 2026 15:42:17.250 Z",
            "8 Oct 2026 21:12:17.250 +05:30",
            "8 Oct 2026 08:42:17.250 -0700",
        ] {
            assert_eq!(parse_iso_millis(written), instant, "{written}");
        }
        for (legacy, iso) in [
            ("October 31, 2026 12:00 UTC", "2026-10-31T12:00:00Z"),
            ("October 1, 2026 12:00 UTC", "2026-10-01T12:00:00Z"),
            ("1 Oct 2026 12:00 +2359", "2026-09-30T12:01:00Z"),
        ] {
            assert_eq!(parse_iso_millis(legacy), parse_iso_millis(iso), "{legacy}");
        }
        for input in [
            "junk 8 Oct 2026 12:00 UTC",
            "October 0, 2026 12:00 UTC",
            "October 32, 2026 12:00 UTC",
            "October +8, 2026 12:00 UTC",
            "October 8, 2026 24:00 UTC",
            "October 8, 2026 12:00:00:00 UTC",
            "October 8, 2026 12:00 +2400",
            "October 8, 2026 12:00 +0060",
            "October 8, 2026 12:60 UTC",
            "October 8, 2026 12:00:60 UTC",
            "October 8, 2026 12:00:00.2x UTC",
            "October 8, 2026 12:00 +05-30",
        ] {
            assert_eq!(parse_iso_millis(input), None, "{input}");
        }
    }

    #[test]
    fn rejects_invalid_calendar_and_clock_values() {
        assert_eq!(parse_iso_millis("2026-02-30"), None);
        assert_eq!(parse_iso_millis("2026-01-01T25:00:00Z"), None);
        assert_eq!(parse_iso_millis("not a date"), None);
    }

    #[test]
    fn parses_only_explicitly_zoned_legacy_forms() {
        let october = parse_iso_millis("2026-10-08T12:00:00Z");
        assert_eq!(parse_iso_millis("October 8, 2026 12:00 UTC"), october);
        assert_eq!(parse_iso_millis("Thu, 8 Oct 2026 12:00:00 +0000"), october);
        assert_eq!(parse_iso_millis("8 October 2026 15:00:00 +0300"), october);
        assert_eq!(parse_iso_millis("October 8, 2026 12:00"), None);
        assert_eq!(parse_iso_millis("October 8, 2026 12:00 PST"), None);
        assert_eq!(parse_iso_millis("February 29, 2025 12:00 UTC"), None);
    }
}
