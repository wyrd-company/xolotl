use jiff::{Timestamp, tz::Offset};

/// Keep the existing RFC 3339 precision: omit zero fractions and otherwise
/// print milliseconds, microseconds or nanoseconds without losing precision.
pub(crate) fn fractional_precision(t: Timestamp) -> usize {
    match t.subsec_nanosecond() {
        0 => 0,
        ns if ns % 1_000_000 == 0 => 3,
        ns if ns % 1_000 == 0 => 6,
        _ => 9,
    }
}

pub(crate) fn rfc3339_with_offset(t: Timestamp) -> String {
    format!("{:.precision$}", t.display_with_offset(Offset::UTC), precision = fractional_precision(t))
}

pub(crate) fn parse_unix_seconds(value: &str) -> Option<i64> {
    let t: Timestamp = value.parse().ok()?;
    // Unix seconds round down, even for fractional times before the epoch.
    Some(t.as_second() - i64::from(t.subsec_nanosecond() < 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn management_timestamps_keep_the_numeric_utc_offset_and_fractional_precision() {
        for (input, expected) in [
            ("2026-01-01T00:00:00Z", "2026-01-01T00:00:00+00:00"),
            ("2026-01-01T00:00:00.12Z", "2026-01-01T00:00:00.120+00:00"),
            ("2026-01-01T00:00:00.1234Z", "2026-01-01T00:00:00.123400+00:00"),
            ("2026-01-01T00:00:00.12345678Z", "2026-01-01T00:00:00.123456780+00:00"),
        ] {
            let ts = input.parse::<Timestamp>().unwrap();
            assert_eq!(rfc3339_with_offset(ts), expected);
            assert_eq!(expected.parse::<Timestamp>().unwrap(), ts);
        }
    }

    #[test]
    fn fractional_unix_seconds_are_floored() {
        assert_eq!(parse_unix_seconds("1969-12-31T23:59:59.5Z"), Some(-1));
        assert_eq!(parse_unix_seconds("1970-01-01T01:00:00.5+01:00"), Some(0));
        assert_eq!(parse_unix_seconds("unavailable"), None);
    }
}
