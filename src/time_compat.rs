//! Preserve the wire formats and lifetime grammar from 0.3.x without relying
//! on the unmaintained chrono/humantime crates.
use anyhow::{Context, Result, ensure};
use std::{iter::Peekable, str::Chars, time::Duration};
use time::{
    OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339, macros::format_description,
};

fn digits(chars: &mut Peekable<Chars<'_>>) -> Result<(u64, usize)> {
    let mut value = 0u64;
    let mut count = 0usize;
    while let Some(c) = chars.peek().copied() {
        if c.is_whitespace() {
            chars.next();
        } else if let Some(digit) = c.to_digit(10).filter(|_| c.is_ascii_digit()) {
            chars.next();
            value = value
                .checked_mul(10)
                .and_then(|n| n.checked_add(u64::from(digit)))
                .context("duration number overflow")?;
            count += 1;
        } else {
            break;
        }
    }
    ensure!(count > 0, "duration number expected");
    Ok((value, count))
}

#[derive(Clone, Copy)]
enum Scale {
    Nanos(u64),
    Seconds(u64),
}

impl Scale {
    fn whole(self, amount: u64) -> Result<(u64, u64)> {
        let (scale, nanos) = match self {
            Self::Nanos(n) => (n, true),
            Self::Seconds(s) => (s, false),
        };
        let n = amount
            .checked_mul(scale)
            .context("duration number overflow")?;
        Ok(if nanos { (0, n) } else { (n, 0) })
    }

    fn fractional(self, numerator: u64, count: usize) -> Result<(u64, u64)> {
        let divisor = 10u64
            .checked_pow(u32::try_from(count)?)
            .context("duration fraction overflow")?;
        // Legacy fractional hours and larger units require exact whole seconds;
        // seconds and minutes accept nanosecond precision. Fractional ns were
        // rejected even for a zero fraction. Preserve these boundaries.
        let fractional_scale = match self {
            Self::Nanos(1) => anyhow::bail!("fractional nanoseconds are not supported"),
            Self::Nanos(n) => Self::Nanos(n),
            Self::Seconds(s @ (1 | 60)) => Self::Nanos(s * 1_000_000_000),
            Self::Seconds(s) => Self::Seconds(s),
        };
        let scale = match fractional_scale {
            Self::Nanos(n) | Self::Seconds(n) => n,
        };
        let scaled = numerator
            .checked_mul(scale)
            .context("duration fraction overflow")?;
        ensure!(
            scaled % divisor == 0,
            "duration precision is not representable"
        );
        let part = scaled / divisor;
        Ok(match fractional_scale {
            Self::Nanos(_) => (0, part),
            Self::Seconds(_) => (part, 0),
        })
    }
}

// Retain the old pre-normalization u64 subsecond bound, but normalize and
// check the carry explicitly so a maximal seconds value cannot panic.
fn checked_sum(total: Duration, (seconds, nanos): (u64, u64)) -> Result<Duration> {
    let sub = u64::from(total.subsec_nanos())
        .checked_add(nanos)
        .context("duration overflow")?;
    let secs = total
        .as_secs()
        .checked_add(seconds)
        .and_then(|n| n.checked_add(sub / 1_000_000_000))
        .context("duration overflow")?;
    Ok(Duration::new(secs, (sub % 1_000_000_000) as u32))
}

/// Parse the legacy unsigned, unit-suffixed lifetime; numeric/signed policy
/// stays with the calling API/CLI. Month and year are fixed approximate units,
/// not calendar arithmetic. Every operation is checked before publication.
pub fn parse_duration(text: &str) -> Result<Duration> {
    if text == "0" {
        return Ok(Duration::ZERO);
    }
    let mut chars = text.trim().chars().peekable();
    ensure!(chars.peek().is_some(), "empty duration");
    let mut total = Duration::ZERO;
    while chars.peek().is_some() {
        let (whole, _) = digits(&mut chars)?;
        let fraction = if chars.peek() == Some(&'.') {
            chars.next();
            Some(digits(&mut chars)?)
        } else {
            None
        };
        let mut unit = String::new();
        while let Some(c) = chars.peek().copied() {
            if c.is_ascii_alphabetic() || c == 'µ' {
                unit.push(c);
                ensure!(unit.len() <= 8, "unknown duration unit");
                chars.next();
            } else {
                break;
            }
        }
        let scale = match unit.as_str() {
            "nanos" | "nsec" | "ns" => Scale::Nanos(1),
            "usec" | "us" | "µs" => Scale::Nanos(1_000),
            "millis" | "msec" | "ms" => Scale::Nanos(1_000_000),
            "seconds" | "second" | "secs" | "sec" | "s" => Scale::Seconds(1),
            "minutes" | "minute" | "min" | "mins" | "m" => Scale::Seconds(60),
            "hours" | "hour" | "hr" | "hrs" | "h" => Scale::Seconds(3_600),
            "days" | "day" | "d" => Scale::Seconds(86_400),
            "weeks" | "week" | "wk" | "wks" | "w" => Scale::Seconds(604_800),
            "months" | "month" | "M" => Scale::Seconds(2_630_016),
            "years" | "year" | "yr" | "yrs" | "y" => Scale::Seconds(31_557_600),
            _ => anyhow::bail!("unknown or missing duration unit"),
        };
        total = checked_sum(total, scale.whole(whole)?)?;
        if let Some((numerator, count)) = fraction {
            total = checked_sum(total, scale.fractional(numerator, count)?)?;
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
    }
    Ok(total)
}

#[cfg(any(feature = "inference", test))]
pub fn timestamp_micros(value: OffsetDateTime) -> i64 {
    i64::try_from(value.unix_timestamp_nanos().div_euclid(1_000))
        .expect("time's supported dates fit i64 microseconds")
}

pub fn parse_created(text: &str) -> i64 {
    OffsetDateTime::parse(text, &Rfc3339).map_or(0, OffsetDateTime::unix_timestamp)
}

fn format_utc_seconds(value: OffsetDateTime) -> String {
    value
        .to_offset(UtcOffset::UTC)
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second]"
        ))
        .expect("UTC timestamp uses a fixed supported format")
}

pub fn rfc3339_nanos(value: OffsetDateTime) -> String {
    let base = format_utc_seconds(value);
    format!("{base}.{:09}Z", value.nanosecond())
}

#[cfg(any(feature = "inference", test))]
pub fn rfc3339_expiry(value: OffsetDateTime) -> String {
    let base = format_utc_seconds(value);
    let nanos = value.nanosecond();
    let fraction = if nanos == 0 {
        String::new()
    } else if nanos.is_multiple_of(1_000_000) {
        format!(".{:03}", nanos / 1_000_000)
    } else if nanos.is_multiple_of(1_000) {
        format!(".{:06}", nanos / 1_000)
    } else {
        format!(".{nanos:09}")
    };
    format!("{base}{fraction}+00:00")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_duration_reference_vectors() {
        // Recorded against humantime 2.4.0 before removal.
        for (s, expected) in [
            ("0", (0, 0)),
            ("1s", (1, 0)),
            ("1h30m", (5400, 0)),
            ("1 h 30 min", (5400, 0)),
            ("2hours 3seconds", (7203, 0)),
            ("1 2m", (720, 0)),
            ("1.5s", (1, 500_000_000)),
            ("1.5h", (5400, 0)),
            ("1.001us", (0, 1001)),
            ("0.000000001s", (0, 1)),
            ("1.25m", (75, 0)),
            ("1.5M", (3945024, 0)),
            ("0.5y", (15778800, 0)),
            ("1week", (604800, 0)),
            ("1nanos", (0, 1)),
            ("1usec", (0, 1000)),
            ("1µs", (0, 1000)),
            ("1millis", (0, 1000000)),
            ("1msec", (0, 1000000)),
            ("1min 500ms", (60, 500000000)),
            ("10y", (315576000, 0)),
            ("3650d", (315360000, 0)),
            ("18446744073709551615s", (u64::MAX, 0)),
        ] {
            assert_eq!(
                parse_duration(s)
                    .map(|d| (d.as_secs(), d.subsec_nanos()))
                    .unwrap(),
                expected,
                "{s}"
            );
        }
        for s in [
            "",
            " 0 ",
            "1",
            "0.1ns",
            "1.0ns",
            "1.0001us",
            "0.0000000001s",
            "0.0001h",
            "1μs",
            "1. s",
            "1..2s",
            "1s2",
            "1s+2s",
            "1hours min",
            "1e3s",
            "100000000000000000000s",
            "18446744073709551615s 1s",
            "18446744073709551615s 1000ms",
            "1ns 18446744073709551615ns",
        ] {
            assert!(parse_duration(s).is_err(), "{s}");
        }
    }
    #[test]
    fn timestamp_reference_vectors() {
        for (s, seconds) in [
            ("2026-12-25T02:00:00Z", 1798164000),
            ("2026-12-25T02:00:00.123456789Z", 1798164000),
            ("2026-12-25T10:00:00+08:00", 1798164000),
            ("1969-12-31T23:59:59.999999999Z", -1),
            ("2026-12-25t02:00:00z", 1798164000),
            ("2016-12-31T23:59:60Z", 1483228799),
            ("2025-01-01 00:00:00Z", 1735689600),
            ("2025-01-01T00:00:00.123456789123Z", 1735689600),
            ("2024-02-30T10:00:00Z", 0),
            ("bad", 0),
        ] {
            assert_eq!(parse_created(s), seconds, "{s}");
        }
        let t = OffsetDateTime::parse("2026-12-25T10:00:00.123456789+08:00", &Rfc3339).unwrap();
        assert_eq!(rfc3339_nanos(t), "2026-12-25T02:00:00.123456789Z");
        assert_eq!(
            timestamp_micros(
                OffsetDateTime::parse("1969-12-31T23:59:59.999999999Z", &Rfc3339).unwrap()
            ),
            -1
        );
        for (raw, expiry) in [
            ("2026-12-25T02:00:00Z", "2026-12-25T02:00:00+00:00"),
            ("2026-12-25T02:00:00.120Z", "2026-12-25T02:00:00.120+00:00"),
            (
                "2026-12-25T02:00:00.123450Z",
                "2026-12-25T02:00:00.123450+00:00",
            ),
            (
                "2026-12-25T02:00:00.123456789Z",
                "2026-12-25T02:00:00.123456789+00:00",
            ),
        ] {
            let t = OffsetDateTime::parse(raw, &Rfc3339).unwrap();
            assert_eq!(rfc3339_expiry(t), expiry);
        }
    }
}
