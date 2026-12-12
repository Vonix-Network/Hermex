//! Small, dependency-free calendar helpers shared by the mobile and X Search
//! tool contracts.
//!
//! The oracle validates reminder bounds with `datetime.fromisoformat` and
//! X Search dates with `datetime.strptime("%Y-%m-%d")`. These helpers cover
//! the documented forms (a `YYYY-MM-DD` day and an ISO 8601 date-time with a
//! required timezone) without pulling a date-time crate into the build. Only
//! validity, ordering, and equality are promised; no wall-clock zone database
//! is carried.

/// Parse `YYYY-MM-DD` and return `(year, month, day)` when the calendar date
/// is real (including leap days).
pub(super) fn parse_day(value: &str) -> Option<(i32, u32, u32)> {
    let bytes = value.as_bytes();
    if !value.is_ascii() || bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_digits(&value[0..4])?;
    let month = parse_digits(&value[5..7])?;
    let day = parse_digits(&value[8..10])?;
    if year == 0
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year as i32, month)
    {
        return None;
    }
    Some((year as i32, month, day))
}

/// Parse an ISO 8601 date-time carrying a timezone, returning
/// `(year, month, day, hour, minute, second, offset_seconds)`.
///
/// Accepted: `YYYY-MM-DD[T ]HH:MM[:SS[.ffffff]](Z|±HH[:MM]|±HHMM)`.
pub(super) fn parse_iso_datetime(value: &str) -> Option<(i32, u32, u32, u32, u32, u32, i32)> {
    if !value.is_ascii() {
        return None;
    }
    let (year, month, day) = parse_day(value.get(0..10)?)?;
    let separator = value.as_bytes().get(10).copied()?;
    if separator != b'T' && separator != b' ' {
        return None;
    }
    let rest = value.get(11..)?;
    let (time_part, offset_seconds) = split_timezone(rest)?;
    let (hour, minute, second) = parse_clock(time_part)?;
    Some((year, month, day, hour, minute, second, offset_seconds))
}

/// Whole seconds for ordering ISO date-times (the epoch value is approximate;
/// only the ordering and equality of two parsed values matter here).
pub(super) fn iso_datetime_seconds(value: &str) -> Option<i64> {
    let (year, month, day, hour, minute, second, offset) = parse_iso_datetime(value)?;
    Some(
        days_from_civil(year, month, day) * 86_400
            + i64::from(hour) * 3_600
            + i64::from(minute) * 60
            + i64::from(second)
            - i64::from(offset),
    )
}

/// Days since 1970-01-01 for a proleptic Gregorian civil date.
pub(super) fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(year) - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Today's UTC civil date.
pub(super) fn today_utc() -> (i32, u32, u32) {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    civil_from_days(seconds.div_euclid(86_400))
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year as i32, month as u32, day as u32)
}

fn split_timezone(rest: &str) -> Option<(&str, i32)> {
    if let Some(stripped) = rest.strip_suffix('Z') {
        return Some((stripped, 0));
    }
    let bytes = rest.as_bytes();
    // The date's hyphens are before `rest`; any sign here starts the offset.
    let position = bytes
        .iter()
        .rposition(|byte| *byte == b'+' || *byte == b'-')?;
    let (time, zone) = rest.split_at(position);
    let sign = if bytes[position] == b'-' { -1 } else { 1 };
    let zone = &zone[1..];
    let (hours, minutes) = match zone.len() {
        2 => (parse_digits(zone)?, 0),
        4 => (parse_digits(&zone[0..2])?, parse_digits(&zone[2..4])?),
        5 if zone.as_bytes()[2] == b':' => (parse_digits(&zone[0..2])?, parse_digits(&zone[3..5])?),
        _ => return None,
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some((time, sign * (hours as i32 * 3_600 + minutes as i32 * 60)))
}

fn parse_clock(value: &str) -> Option<(u32, u32, u32)> {
    let (clock, fraction) = match value.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (value, None),
    };
    if let Some(fraction) = fraction {
        if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
    }
    let mut parts = clock.split(':');
    let hour = parse_digits(parts.next()?)?;
    let minute = parse_digits(parts.next()?)?;
    let second = match parts.next() {
        Some(second) => parse_digits(second)?,
        None => 0,
    };
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some((hour, minute, second))
}

fn parse_digits(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_days_and_rejects_impossible_calendar_dates() {
        assert_eq!(parse_day("2026-10-12"), Some((2026, 10, 12)));
        assert_eq!(parse_day("2024-02-29"), Some((2024, 2, 29)));
        assert_eq!(parse_day("2026-02-29"), None);
        assert_eq!(parse_day("2026-13-01"), None);
        assert_eq!(parse_day("2026-10-1"), None);
    }

    #[test]
    fn parses_timezone_aware_date_times_and_orders_them() {
        assert_eq!(
            parse_iso_datetime("2026-10-12T09:00:00+02:00"),
            Some((2026, 10, 12, 9, 0, 0, 7_200))
        );
        assert_eq!(
            parse_iso_datetime("2026-10-12 09:00:00.250Z"),
            Some((2026, 10, 12, 9, 0, 0, 0))
        );
        assert_eq!(parse_iso_datetime("2026-10-12T09:00:00"), None);
        assert_eq!(parse_iso_datetime("tomorrow"), None);
        let earlier = iso_datetime_seconds("2026-10-12T09:00:00+02:00").unwrap();
        let later = iso_datetime_seconds("2026-10-12T08:00:00Z").unwrap();
        assert!(earlier < later);
    }

    #[test]
    fn civil_day_round_trips() {
        for (year, month, day) in [(1970, 1, 1), (2026, 12, 12), (2000, 2, 29)] {
            let days = days_from_civil(year, month, day);
            assert_eq!(civil_from_days(days), (year, month, day));
        }
    }
}
