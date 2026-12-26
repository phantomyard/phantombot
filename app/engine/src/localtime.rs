//! Local times as the engine prints them for people: `formatLocal`
//! (src/lib/scheduleParser.ts), `Sun, Dec 20, 2026, 05:05 PM GMT+1`, and the
//! short clock.
//!
//! TypeScript asks ICU, which in Bun is always en-US. That names the North
//! American zones (and Bermuda, Honolulu) by abbreviation and every other zone
//! by its offset. One difference is deliberate: Bun joins date and time with
//! " at " on macOS and ", " elsewhere, and this prints ", " everywhere.

use crate::tz::{process_zone, process_zone_name, Local};

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// (standard, daylight, zones): every zone Bun prints by name, asked of Bun
/// for all of them.
const NAMED: [(&str, &str, &str); 9] = [
    ("HAST", "HADT", "America/Adak America/Atka US/Aleutian"),
    (
        "AKST",
        "AKDT",
        "America/Anchorage America/Juneau America/Metlakatla America/Nome \
        America/Sitka America/Yakutat US/Alaska",
    ),
    (
        "AST",
        "ADT",
        "America/Anguilla America/Antigua America/Aruba America/Barbados \
        America/Blanc-Sablon America/Curacao America/Dominica America/Grenada \
        America/Guadeloupe America/Kralendijk America/Lower_Princes \
        America/Marigot America/Martinique America/Montserrat \
        America/Port_of_Spain America/Puerto_Rico America/Santo_Domingo \
        America/St_Barthelemy America/St_Kitts America/St_Lucia \
        America/St_Thomas America/St_Vincent America/Tortola America/Virgin \
        America/Glace_Bay America/Goose_Bay America/Halifax America/Moncton \
        America/Thule Atlantic/Bermuda Canada/Atlantic",
    ),
    (
        "EST",
        "EDT",
        "America/Atikokan America/Cancun America/Cayman America/Coral_Harbour \
        America/Jamaica America/Panama EST Jamaica America/Detroit \
        America/Grand_Turk America/Indiana/Indianapolis America/Indiana/Marengo \
        America/Indiana/Petersburg America/Indiana/Vevay \
        America/Indiana/Vincennes America/Indiana/Winamac America/Iqaluit \
        America/Kentucky/Louisville America/Kentucky/Monticello America/Montreal \
        America/Nassau America/New_York America/Nipigon America/Pangnirtung \
        America/Port-au-Prince America/Thunder_Bay America/Toronto EST5EDT \
        US/East-Indiana US/Eastern US/Michigan Canada/Eastern \
        America/Indianapolis America/Louisville America/Fort_Wayne",
    ),
    (
        "CST",
        "CDT",
        "America/Bahia_Banderas America/Belize America/Chihuahua \
        America/Costa_Rica America/El_Salvador America/Guatemala America/Managua \
        America/Merida America/Mexico_City America/Monterrey America/Regina \
        America/Swift_Current America/Tegucigalpa America/Chicago \
        America/Indiana/Knox America/Indiana/Tell_City America/Matamoros \
        America/Menominee America/North_Dakota/Beulah \
        America/North_Dakota/Center America/North_Dakota/New_Salem \
        America/Ojinaga America/Rainy_River America/Rankin_Inlet \
        America/Resolute America/Winnipeg CST6CDT US/Central US/Indiana-Starke \
        Canada/Central Canada/Saskatchewan Mexico/General America/Knox_IN",
    ),
    (
        "MST",
        "MDT",
        "America/Boise America/Cambridge_Bay America/Ciudad_Juarez America/Denver \
        America/Edmonton America/Inuvik America/Shiprock America/Yellowknife \
        MST7MDT America/Creston America/Dawson_Creek America/Fort_Nelson \
        America/Phoenix MST US/Arizona US/Mountain Canada/Mountain Navajo",
    ),
    (
        "PST",
        "PDT",
        "America/Ensenada America/Los_Angeles America/Santa_Isabel \
        America/Tijuana America/Vancouver PST8PDT US/Pacific Canada/Pacific \
        Mexico/BajaNorte",
    ),
    (
        "HST",
        "HST",
        "HST Pacific/Honolulu Pacific/Johnston US/Hawaii",
    ),
    (
        "UTC",
        "UTC",
        "UTC Etc/UCT Etc/UTC Etc/Universal Etc/Zulu UCT Universal Zulu",
    ),
];

/// The zone as printed next to a time in it.
fn zone_label(zone: &str, dst: bool, offset_ms: i64) -> String {
    let named = NAMED
        .iter()
        .find(|(_, _, zones)| zones.split(' ').any(|z| z.eq_ignore_ascii_case(zone)));
    match named {
        Some((std, day, _)) => if dst { day } else { std }.to_string(),
        None => gmt_offset(offset_ms / 1000),
    }
}

/// `toLocaleString(undefined, …)` with `formatLocal`'s options.
fn render(l: &Local, zone: &str) -> String {
    format!(
        "{}, {} {}, {}, {} {zone}",
        WEEKDAYS[l.weekday as usize % 7],
        MONTHS[(l.month as usize + 11) % 12],
        l.day,
        l.year,
        clock(l.hour, l.minute),
    )
}

/// `formatLocal(new Date(ms))`, in this process's zone.
pub fn format_local(ms: i64) -> String {
    let zone = process_zone();
    let l = zone.local_of(ms);
    let label = zone_label(&process_zone_name(), zone.is_dst_at(ms), l.offset_ms);
    render(&l, &label)
}

/// `toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })` as Bun's
/// en-US ICU prints it: 12-hour clock, 2-digit hour, plain space before the
/// meridiem (`03:15 AM`, `12:00 PM`).
pub fn clock(hour: u32, minute: u32) -> String {
    let h12 = match hour % 12 {
        0 => 12,
        h => h,
    };
    let ampm = if hour < 12 { "AM" } else { "PM" };
    format!("{h12:02}:{minute:02} {ampm}")
}

/// `shortTime`'s local clock reading ([`clock`], in this process's zone).
pub fn clock_local(ms: i64) -> String {
    let (h, m) = local_hour_minute(ms);
    clock(h, m)
}

/// The local 24-hour wall-clock reading `(hour, minute)` of a Unix
/// millisecond instant (`Date#getHours`/`getMinutes`).
pub fn local_hour_minute(ms: i64) -> (u32, u32) {
    let l = process_zone().local_of(ms);
    (l.hour, l.minute)
}

/// The local 24-hour wall-clock reading `HH:MM:SS` of a Unix millisecond
/// instant (`Date#getHours`/`getMinutes`/`getSeconds` zero-padded) — the
/// System log pane's `timeOf`.
pub fn local_clock_hms(ms: i64) -> String {
    let l = process_zone().local_of(ms);
    format!("{:02}:{:02}:{:02}", l.hour, l.minute, l.second)
}

/// ICU's short localized GMT format: `GMT`, `GMT+1`, `GMT-3`, `GMT+5:30`.
fn gmt_offset(offset_s: i64) -> String {
    if offset_s == 0 {
        return "GMT".into();
    }
    let sign = if offset_s < 0 { '-' } else { '+' };
    let m = offset_s.abs() / 60;
    match m % 60 {
        0 => format!("GMT{sign}{}", m / 60),
        mm => format!("GMT{sign}{}:{mm:02}", m / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tz::Zone;

    #[test]
    fn clock_matches_icu_time_of_day() {
        // Recorded from Bun's en-US `toLocaleTimeString` with hour + minute.
        assert_eq!(clock(0, 5), "12:05 AM");
        assert_eq!(clock(3, 15), "03:15 AM");
        assert_eq!(clock(9, 5), "09:05 AM");
        assert_eq!(clock(12, 0), "12:00 PM");
        assert_eq!(clock(23, 59), "11:59 PM");
    }

    #[test]
    fn renders_as_bun_does() {
        // Recorded from Bun (TZ=...).
        let cases = [
            (
                "Europe/Amsterdam",
                "2026-12-20T16:05:00Z",
                "Sun, Dec 20, 2026, 05:05 PM GMT+1",
            ),
            (
                "Europe/Amsterdam",
                "2026-07-01T00:05:00Z",
                "Wed, Jul 1, 2026, 02:05 AM GMT+2",
            ),
            (
                "Europe/London",
                "2026-12-20T16:05:00Z",
                "Sun, Dec 20, 2026, 04:05 PM GMT",
            ),
            (
                "Etc/UTC",
                "2026-01-15T00:00:00Z",
                "Thu, Jan 15, 2026, 12:00 AM UTC",
            ),
            (
                "Asia/Kolkata",
                "2026-01-15T00:00:00Z",
                "Thu, Jan 15, 2026, 05:30 AM GMT+5:30",
            ),
            (
                "Asia/Kathmandu",
                "2026-01-15T00:00:00Z",
                "Thu, Jan 15, 2026, 05:45 AM GMT+5:45",
            ),
            (
                "Atlantic/Azores",
                "2026-03-01T10:00:00Z",
                "Sun, Mar 1, 2026, 09:00 AM GMT-1",
            ),
            (
                "America/Tegucigalpa",
                "2026-07-15T12:30:00Z",
                "Wed, Jul 15, 2026, 06:30 AM CST",
            ),
            (
                "America/New_York",
                "2026-07-15T12:30:00Z",
                "Wed, Jul 15, 2026, 08:30 AM EDT",
            ),
            (
                "US/Pacific",
                "2026-12-20T16:05:00Z",
                "Sun, Dec 20, 2026, 08:05 AM PST",
            ),
            (
                "Pacific/Honolulu",
                "2026-12-20T16:05:00Z",
                "Sun, Dec 20, 2026, 06:05 AM HST",
            ),
        ];
        for (name, iso, want) in cases {
            let zone = Zone::load(name).unwrap();
            let ms = crate::js::parse_iso(iso).unwrap() as i64;
            let l = zone.local_of(ms);
            let label = zone_label(name, zone.is_dst_at(ms), l.offset_ms);
            assert_eq!(render(&l, &label), want, "{name}");
        }
    }

    #[test]
    fn every_named_zone_exists() {
        for (_, _, zones) in NAMED {
            for z in zones.split(' ') {
                assert!(Zone::load(z).is_some(), "{z}");
            }
        }
    }
}
