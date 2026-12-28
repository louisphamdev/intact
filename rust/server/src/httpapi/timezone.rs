//! The day of the usage totals. Stored times are in UTC; the total is the one value that a person reads as a
//! calendar day, so its day follows the operator's clock: on a GMT+7 server a UTC day rolls over at 07:00.

use std::sync::OnceLock;

use jiff::tz::{TimeZone, offset};

/// INTACT_TZ names an IANA zone. When it is empty or unknown, the zone is a fixed GMT+7, Vietnam's offset all
/// year.
fn zone() -> TimeZone {
    static ZONE: OnceLock<TimeZone> = OnceLock::new();
    let named = || std::env::var("INTACT_TZ").ok().filter(|n| !n.is_empty()).and_then(|n| TimeZone::get(&n).ok());
    ZONE.get_or_init(|| named().unwrap_or_else(|| TimeZone::fixed(offset(7)))).clone()
}

/// The calendar day of `t` in the report zone, as "2006-01-02".
pub fn usage_day(t: jiff::Timestamp) -> String {
    day_in(t, zone())
}

fn day_in(t: jiff::Timestamp, zone: TimeZone) -> String {
    t.to_zoned_datetime(zone).strftime("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_starts_at_local_midnight() {
        let t = |s: &str| s.parse::<jiff::Timestamp>().unwrap();
        for (at, hours, day) in [
            ("2026-12-27T16:59:59Z", 7, "2026-12-27"),
            ("2026-12-27T17:00:00Z", 7, "2026-12-28"),
            ("2026-12-28T03:00:00Z", -5, "2026-12-27"),
        ] {
            assert_eq!(day_in(t(at), TimeZone::fixed(offset(hours))), day);
        }
    }
}
