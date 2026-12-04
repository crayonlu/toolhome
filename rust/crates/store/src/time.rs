//! RFC 3339 timestamps in the exact shape `Date#toISOString` produces
//! (`2026-12-04T09:30:00.000Z`), so rows stay byte-identical across runtimes.

use chrono::{DateTime, SecondsFormat, Utc};

pub fn to_iso(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn parse_iso(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .map(|parsed| parsed.with_timezone(&Utc))
        .unwrap_or_else(|_| DateTime::<Utc>::UNIX_EPOCH)
}

pub fn now_iso() -> String {
    to_iso(Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_javascript() {
        let timestamp = DateTime::parse_from_rfc3339("2026-12-04T09:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(to_iso(timestamp), "2026-12-04T09:30:00.000Z");
    }

    #[test]
    fn round_trips() {
        let text = "2026-12-04T09:30:00.123Z";
        assert_eq!(to_iso(parse_iso(text)), text);
    }
}
