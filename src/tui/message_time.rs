//! Message times in the terminal app: the local time above a message, with
//! the date when it isn't today, on the clock the host's locale prefers.

use jiff::tz::TimeZone;
use jiff::ZonedDateTime;

use crate::time::Timestamp;

/// The host's zone and clock, resolved once per view.
#[derive(Debug, Clone, PartialEq)]
pub struct MessageTimeStyle {
    pub twelve_hour: bool,
    pub zone: TimeZone,
}

impl MessageTimeStyle {
    pub fn from_host() -> Self {
        let locale = ["LC_ALL", "LC_TIME", "LANG"]
            .iter()
            .filter_map(|key| std::env::var(key).ok())
            .find(|value| !value.is_empty())
            .unwrap_or_default();
        Self {
            twelve_hour: locale_prefers_12h(&locale),
            zone: TimeZone::try_system().unwrap_or(TimeZone::UTC),
        }
    }

    /// `2:05 PM` today, `Dec 3, 2:05 PM` this year, `Dec 3, 2025, 2:05 PM` before.
    pub fn label(&self, at: Timestamp, now: Timestamp) -> String {
        let (at, now) = (self.zoned(at), self.zoned(now));
        let time = at.strftime(if self.twelve_hour {
            "%-I:%M %p"
        } else {
            "%H:%M"
        });
        if at.date() == now.date() {
            time.to_string()
        } else if at.year() == now.year() {
            format!("{}, {time}", at.strftime("%b %-d"))
        } else {
            format!("{}, {time}", at.strftime("%b %-d, %Y"))
        }
    }

    /// The day labels are built for; they read differently once it changes.
    pub fn day(&self, now: Timestamp) -> jiff::civil::Date {
        self.zoned(now).date()
    }

    /// How long until the next local midnight, when today's labels gain a date.
    pub fn stale_after(&self, now: Timestamp) -> Option<std::time::Duration> {
        let now = self.zoned(now);
        let midnight = now.tomorrow().ok()?.start_of_day().ok()?;
        let secs = midnight.timestamp().as_second() - now.timestamp().as_second();
        u64::try_from(secs).ok().map(std::time::Duration::from_secs)
    }

    fn zoned(&self, at: Timestamp) -> ZonedDateTime {
        jiff::Timestamp::from_millisecond(at.as_millis())
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
            .to_zoned_datetime(self.zone.clone())
    }
}

/// Languages that write times on a 12 hour clock, per CLDR as ICU (and so the browser)
/// resolves them.
const TWELVE_HOUR_LANGUAGES: &[&str] = &[
    "aa", "agr", "ak", "am", "an", "anp", "ar", "as", "ayc", "ber", "bhb", "bho", "bi", "bn",
    "brx", "byn", "chr", "ckb", "crh", "csb", "doi", "dv", "dz", "ee", "el", "en", "fil", "gez",
    "gu", "hak", "hi", "hif", "hne", "ht", "ik", "iu", "kab", "km", "kn", "ko", "kok", "ks", "li",
    "lzh", "mag", "mai", "mhr", "mi", "miq", "mjw", "ml", "mni", "mr", "ms", "nan", "nhn", "niu",
    "nr", "ny", "om", "or", "pa", "pap", "pd", "ph", "pp", "quz", "raj", "sa", "sat", "sd", "sgs",
    "shs", "sid", "sm", "so", "sq", "ss", "ta", "tcy", "te", "the", "ti", "tig", "tl", "to", "tpi",
    "ts", "unm", "ur", "ve", "wa", "wal", "yue", "yuw",
];

/// Common POSIX locales whose region overrides their language's clock.
const REGION_EXCEPTIONS: &[(&str, bool)] = &[
    ("ar_MA", false),
    ("bo_IN", true),
    ("cmn_TW", true),
    ("en_BE", false),
    ("en_BW", false),
    ("en_DK", false),
    ("en_GB", false),
    ("en_IE", false),
    ("en_IL", false),
    ("en_NG", false),
    ("en_SC", false),
    ("en_ZA", false),
    ("en_ZM", false),
    ("en_ZW", false),
    ("es_BO", true),
    ("es_CO", true),
    ("es_CR", true),
    ("es_CU", true),
    ("es_DO", true),
    ("es_EC", true),
    ("es_GT", true),
    ("es_HN", true),
    ("es_MX", true),
    ("es_NI", true),
    ("es_PA", true),
    ("es_PE", true),
    ("es_PR", true),
    ("es_SV", true),
    ("es_US", true),
    ("es_VE", true),
    ("om_KE", false),
    ("so_KE", false),
    ("sq_MK", false),
    ("ta_LK", false),
    ("tr_CY", true),
    ("zh_HK", true),
    ("zh_SG", true),
    ("zh_TW", true),
];

/// Whether a POSIX locale such as `en_US.UTF-8` or `zh_Hant_TW` writes times on a
/// 12 hour clock, as the browser's `Intl` decides for the same locale.
fn locale_prefers_12h(locale: &str) -> bool {
    let tag = locale.split(['.', '@']).next().unwrap_or_default();
    let mut parts = tag.split(['_', '-']);
    let language = parts.next().unwrap_or_default();
    // A four-letter script subtag may sit between language and region.
    let region = parts.find(|part| part.len() != 4).unwrap_or_default();
    let key = format!("{language}_{region}");
    REGION_EXCEPTIONS
        .iter()
        .find(|(locale, _)| *locale == key)
        .map_or_else(
            || TWELVE_HOUR_LANGUAGES.contains(&language),
            |(_, twelve)| *twelve,
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rfc3339: &str) -> Timestamp {
        Timestamp::parse_rfc3339(rfc3339).unwrap()
    }

    #[test]
    fn labels_add_the_date_when_it_isnt_today() {
        let style = |twelve_hour| MessageTimeStyle {
            twelve_hour,
            zone: TimeZone::get("America/Los_Angeles").unwrap(),
        };
        // 2026-12-16 14:05 in Los Angeles.
        let now = at("2026-12-16T22:05:09Z");
        for (twelve, when, want) in [
            (true, "2026-12-16T22:05:09Z", "2:05 PM"),
            (false, "2026-12-16T22:05:09Z", "14:05"),
            (true, "2026-12-16T08:01:00Z", "12:01 AM"),
            (true, "2026-12-16T07:59:00Z", "Dec 15, 11:59 PM"),
            (false, "2026-11-03T20:00:00Z", "Nov 3, 12:00"),
            (true, "2025-11-03T20:00:00Z", "Nov 3, 2025, 12:00 PM"),
        ] {
            assert_eq!(style(twelve).label(at(when), now), want, "{when}");
        }
        // Midnight in Los Angeles is 08:00 UTC.
        assert_eq!(
            style(true).stale_after(now),
            Some(std::time::Duration::from_secs(9 * 3600 + 54 * 60 + 51))
        );
    }

    #[test]
    fn the_clock_follows_the_locale() {
        for (locale, twelve) in [
            ("en_US.UTF-8", true),
            ("en_GB.UTF-8", false),
            ("zh_Hant_TW", true),
            ("es_MX.UTF-8", true),
            ("ko", true),
            ("de_DE.UTF-8", false),
            ("C.UTF-8", false),
            ("", false),
        ] {
            assert_eq!(locale_prefers_12h(locale), twelve, "{locale}");
        }
    }
}
