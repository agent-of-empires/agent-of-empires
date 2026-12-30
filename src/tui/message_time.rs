//! Message times in the terminal app: the local time above a message on a 24 hour
//! clock, with the date when it isn't today.

use jiff::tz::TimeZone;
use jiff::ZonedDateTime;

use crate::time::Timestamp;

/// The zone message times are read in: the host's, or a fixed one in tests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageClock {
    fixed: Option<TimeZone>,
}

impl MessageClock {
    #[cfg(test)]
    pub fn fixed(zone: TimeZone) -> Self {
        Self { fixed: Some(zone) }
    }

    /// The zone now. jiff caches the host's for five minutes, so a changed zone
    /// shows within that.
    pub fn zone(&self) -> TimeZone {
        self.fixed
            .clone()
            .unwrap_or_else(|| TimeZone::try_system().unwrap_or(TimeZone::UTC))
    }
}

/// `14:05` today, `Dec 3, 14:05` this year, `Dec 3, 2025, 14:05` before.
pub fn label(zone: &TimeZone, at: Timestamp, now: Timestamp) -> String {
    let (at, now) = (zoned(zone, at), zoned(zone, now));
    let time = at.strftime("%H:%M");
    if at.date() == now.date() {
        time.to_string()
    } else if at.year() == now.year() {
        format!("{}, {time}", at.strftime("%b %-d"))
    } else {
        format!("{}, {time}", at.strftime("%b %-d, %Y"))
    }
}

/// How long ago, for the end of a row: `now`, `5m`, `3h`, `2d`, then the date. `shortAge` in the
/// web dashboard says the same.
pub fn age(zone: &TimeZone, at: Timestamp, now: Timestamp) -> String {
    let minutes = (now.as_unix_secs() - at.as_unix_secs()).div_euclid(60);
    match minutes {
        ..1 => "now".into(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        1440..10_080 => format!("{}d", minutes / 1440),
        _ => {
            let (at, now) = (zoned(zone, at), zoned(zone, now));
            let format = if at.year() == now.year() {
                "%b %-d"
            } else {
                "%b %-d, %Y"
            };
            at.strftime(format).to_string()
        }
    }
}

/// The day labels are built for; they read differently once it changes.
pub fn day(zone: &TimeZone, now: Timestamp) -> jiff::civil::Date {
    zoned(zone, now).date()
}

/// How long until the next local midnight, when today's labels gain a date.
pub fn stale_after(zone: &TimeZone, now: Timestamp) -> Option<std::time::Duration> {
    let now = zoned(zone, now);
    let midnight = now.tomorrow().ok()?.start_of_day().ok()?;
    let secs = midnight.timestamp().as_second() - now.timestamp().as_second();
    u64::try_from(secs).ok().map(std::time::Duration::from_secs)
}

fn zoned(zone: &TimeZone, at: Timestamp) -> ZonedDateTime {
    jiff::Timestamp::from_millisecond(at.as_millis())
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_zoned_datetime(zone.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rfc3339: &str) -> Timestamp {
        Timestamp::parse_rfc3339(rfc3339).unwrap()
    }

    #[test]
    fn labels_add_the_date_when_it_isnt_today() {
        let zone = TimeZone::get("America/Los_Angeles").unwrap();
        // 2026-12-16 14:05 in Los Angeles.
        let now = at("2026-12-16T22:05:09Z");
        for (when, want) in [
            ("2026-12-16T22:05:09Z", "14:05"),
            ("2026-12-16T08:01:00Z", "00:01"),
            ("2026-12-16T07:59:00Z", "Dec 15, 23:59"),
            ("2026-11-03T20:00:00Z", "Nov 3, 12:00"),
            ("2025-11-03T20:00:00Z", "Nov 3, 2025, 12:00"),
        ] {
            assert_eq!(label(&zone, at(when), now), want, "{when}");
        }
        for (when, want) in [
            ("2026-12-16T22:05:00Z", "now"),
            ("2026-12-16T19:00:00Z", "3h"),
            ("2026-12-12T22:00:00Z", "4d"),
            ("2026-12-01T07:00:00Z", "Nov 30"),
            ("2025-11-03T20:00:00Z", "Nov 3, 2025"),
        ] {
            assert_eq!(age(&zone, at(when), now), want, "{when}");
        }
        // Midnight in Los Angeles is 08:00 UTC.
        assert_eq!(
            stale_after(&zone, now),
            Some(std::time::Duration::from_secs(9 * 3600 + 54 * 60 + 51))
        );
    }
}
