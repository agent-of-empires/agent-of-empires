//! Message times in the terminal app: the local time above a message on a 24 hour
//! clock, with the date when it isn't today.

use jiff::tz::TimeZone;
use jiff::ZonedDateTime;

use crate::time::Timestamp;

/// The zone message times are read in: the host's.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageClock;

impl MessageClock {
    /// The zone now. jiff caches the host's for five minutes, so a changed zone
    /// shows within that.
    pub fn zone(&self) -> TimeZone {
        TimeZone::try_system().unwrap_or(TimeZone::UTC)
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
    fn ages_read_as_short_relative_and_calendar_labels() {
        let zone = TimeZone::get("America/Los_Angeles").unwrap();
        let now = at("2026-12-16T22:05:09Z");
        for (when, want) in [
            ("2026-12-16T22:05:00Z", "now"),
            ("2026-12-16T19:00:00Z", "3h"),
            ("2026-12-12T22:00:00Z", "4d"),
            ("2026-12-01T07:00:00Z", "Nov 30"),
            ("2025-11-03T20:00:00Z", "Nov 3, 2025"),
        ] {
            assert_eq!(age(&zone, at(when), now), want, "{when}");
        }
    }
}
