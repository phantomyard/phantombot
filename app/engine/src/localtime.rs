//! `formatLocal` (src/lib/scheduleParser.ts): a time as the engine prints it
//! for people, `Sun, Dec 20, 2026, 05:05 PM GMT+1`.
//!
//! TypeScript asks ICU (`toLocaleString(undefined, ...)`), and Bun's ICU is
//! always en-US whatever `LANG` says. The hard part is the zone name: en-US
//! ICU names the American zones (`CST`, `EDT`, ...), Bermuda and Honolulu by
//! abbreviation, the UTC aliases `UTC`, and every other zone by its offset
//! (`GMT`, `GMT+1`, `GMT+5:30`). So Rust formats only where the answer is
//! certain, and answers `None` (the command goes to TypeScript) otherwise:
//!
//! - the zone is named by `TZ` or by the `/etc/localtime` link, and is a UTC
//!   alias or a zone under Europe/, Asia/, Africa/, Australia/ or Indian/
//!   (every zone there is offset-named, checked against Bun's ICU for all of
//!   them); `TZDIR`, a POSIX rule in `TZ`, anything else: `None`;
//! - the offset is not zero in an offset-named zone: Bun's ICU prints that
//!   `GMT` in some versions and `GMT+0` in others (London in winter: 1.4
//!   `GMT`, 1.5 `GMT+0`), so Rust cannot know which one TypeScript prints;
//! - the local year is 2000-2100 and the offset is whole minutes (older
//!   dates carry local-mean-time offsets ICU prints with seconds);
//! - Unix only: the offset comes from the C library, which reads the same
//!   zoneinfo. On Windows every formatted time goes to TypeScript.

#[cfg(unix)]
use std::sync::OnceLock;

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The UTC aliases ICU names `UTC` (checked one by one).
const UTC_NAMES: [&str; 7] = [
    "UTC",
    "Etc/UTC",
    "Etc/UCT",
    "Etc/GMT",
    "GMT",
    "Universal",
    "Zulu",
];

/// Areas where every zone is offset-named in en-US.
const OFFSET_AREAS: [&str; 5] = ["Europe/", "Asia/", "Africa/", "Australia/", "Indian/"];

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Naming {
    Utc,
    Offset,
}

/// How a zone name is printed, or `None` when Rust does not know.
pub fn naming(zone: &str) -> Option<Naming> {
    if UTC_NAMES.contains(&zone) {
        return Some(Naming::Utc);
    }
    let rest = OFFSET_AREAS.iter().find_map(|a| zone.strip_prefix(a))?;
    let plain = !rest.is_empty()
        && rest.split('/').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-+".contains(&b))
        });
    plain.then_some(Naming::Offset)
}

/// Local wall-clock fields of an instant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Local {
    pub year: i64,
    /// 1-12.
    pub month: u32,
    pub day: u32,
    /// 0 = Sunday.
    pub weekday: u32,
    pub hour: u32,
    pub minute: u32,
    /// Seconds east of UTC.
    pub offset_s: i64,
}

/// The pure part: fields and naming to the en-US string.
pub fn render(l: &Local, naming: Naming) -> Option<String> {
    if !(2000..=2100).contains(&l.year) || l.offset_s % 60 != 0 {
        return None;
    }
    let zone = match naming {
        Naming::Utc if l.offset_s == 0 => "UTC".to_string(),
        Naming::Utc => return None,
        // ICU prints zero as `GMT` or `GMT+0` depending on the Bun build.
        Naming::Offset if l.offset_s == 0 => return None,
        Naming::Offset => gmt_offset(l.offset_s),
    };
    let h12 = match l.hour % 12 {
        0 => 12,
        h => h,
    };
    let ampm = if l.hour < 12 { "AM" } else { "PM" };
    Some(format!(
        "{}, {} {}, {}, {:02}:{:02} {} {}",
        WEEKDAYS.get(l.weekday as usize)?,
        MONTHS.get((l.month as usize).checked_sub(1)?)?,
        l.day,
        l.year,
        h12,
        l.minute,
        ampm,
        zone
    ))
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

/// The zone TypeScript's ICU would use, by name.
#[cfg(unix)]
fn zone_name() -> Option<String> {
    if std::env::var_os("TZDIR").is_some() {
        return None;
    }
    match std::env::var("TZ") {
        Ok(tz) => {
            // The C library must read the same file: a plain name that exists.
            let dir = std::path::Path::new("/usr/share/zoneinfo");
            (naming(&tz).is_some() && dir.join(&tz).is_file()).then_some(tz)
        }
        Err(std::env::VarError::NotPresent) => {
            let link = std::fs::read_link("/etc/localtime").ok()?;
            let link = link.to_str()?;
            let (_, name) = link.rsplit_once("zoneinfo/")?;
            Some(name.to_string())
        }
        Err(_) => None,
    }
}

#[cfg(unix)]
fn zone() -> Option<Naming> {
    static Z: OnceLock<Option<Naming>> = OnceLock::new();
    *Z.get_or_init(|| {
        let n = naming(&zone_name()?)?;
        // SAFETY: tzset only (re)reads TZ into libc's globals.
        unsafe { tzset() };
        Some(n)
    })
}

#[cfg(unix)]
extern "C" {
    fn tzset();
}

// time_t and tm_gmtoff are i64 here but not on every Unix.
#[cfg(unix)]
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
fn local(ms: i64) -> Option<Local> {
    let t: libc::time_t = ms.div_euclid(1000).try_into().ok()?;
    // SAFETY: localtime_r writes only into the tm we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return None;
    }
    Some(Local {
        year: i64::from(tm.tm_year) + 1900,
        month: u32::try_from(tm.tm_mon + 1).ok()?,
        day: u32::try_from(tm.tm_mday).ok()?,
        weekday: u32::try_from(tm.tm_wday).ok()?,
        hour: u32::try_from(tm.tm_hour).ok()?,
        minute: u32::try_from(tm.tm_min).ok()?,
        offset_s: tm.tm_gmtoff as i64,
    })
}

/// `formatLocal(new Date(ms))`, or `None` when TypeScript should print it.
///
/// Linux only: Bun on macOS formats with Apple's ICU (`Dec 20, 2026 at 05:05 PM`,
/// not `, `), and on Windows Bun does not take its zone from `TZ`; both hand
/// every local time to TypeScript.
#[cfg(target_os = "linux")]
pub fn format_local(ms: i64) -> Option<String> {
    let n = zone()?;
    render(&local(ms)?, n)
}

#[cfg(not(target_os = "linux"))]
pub fn format_local(_ms: i64) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(
        year: i64,
        month: u32,
        day: u32,
        weekday: u32,
        hour: u32,
        minute: u32,
        offset_s: i64,
    ) -> Local {
        Local {
            year,
            month,
            day,
            weekday,
            hour,
            minute,
            offset_s,
        }
    }

    #[test]
    fn renders_as_bun_does() {
        // Recorded from Bun (TZ=...): see the module docs.
        let cases = [
            (
                l(2026, 12, 20, 0, 17, 5, 3600),
                Naming::Offset,
                "Sun, Dec 20, 2026, 05:05 PM GMT+1",
            ),
            (
                l(2026, 7, 1, 3, 2, 5, 7200),
                Naming::Offset,
                "Wed, Jul 1, 2026, 02:05 AM GMT+2",
            ),
            (
                l(2026, 1, 15, 4, 0, 0, 0),
                Naming::Utc,
                "Thu, Jan 15, 2026, 12:00 AM UTC",
            ),
            (
                l(2026, 7, 15, 3, 12, 30, 0),
                Naming::Utc,
                "Wed, Jul 15, 2026, 12:30 PM UTC",
            ),
            (
                l(2026, 1, 15, 4, 5, 30, 19800),
                Naming::Offset,
                "Thu, Jan 15, 2026, 05:30 AM GMT+5:30",
            ),
            (
                l(2026, 1, 15, 4, 5, 45, 20700),
                Naming::Offset,
                "Thu, Jan 15, 2026, 05:45 AM GMT+5:45",
            ),
            (
                l(2026, 7, 15, 3, 23, 0, 37800),
                Naming::Offset,
                "Wed, Jul 15, 2026, 11:00 PM GMT+10:30",
            ),
            (
                l(2026, 3, 1, 0, 9, 0, -3600),
                Naming::Offset,
                "Sun, Mar 1, 2026, 09:00 AM GMT-1",
            ),
        ];
        for (local, n, want) in cases {
            assert_eq!(render(&local, n).as_deref(), Some(want));
        }
    }

    #[test]
    fn a_zero_offset_outside_utc_is_typescripts() {
        // Bun 1.4 prints London in winter `GMT`, Bun 1.5 `GMT+0`.
        assert_eq!(render(&l(2026, 12, 20, 0, 16, 0, 0), Naming::Offset), None);
    }

    #[test]
    fn uncertain_times_and_zones_are_typescripts() {
        assert_eq!(
            render(&l(1890, 7, 15, 2, 12, 47, 1050), Naming::Offset),
            None
        );
        assert_eq!(render(&l(2101, 1, 1, 6, 0, 0, 0), Naming::Utc), None);
        assert_eq!(render(&l(2026, 1, 1, 4, 0, 0, 3600), Naming::Utc), None);
        for z in [
            "America/Tegucigalpa",
            "America/New_York",
            "Atlantic/Bermuda",
            "Pacific/Honolulu",
            "US/Eastern",
            "CET",
            "EST5EDT",
            "Etc/GMT-14",
            "Europe/",
            "Europe/../x",
            "CET-1CEST",
            "",
        ] {
            assert_eq!(naming(z), None, "{z}");
        }
        assert_eq!(naming("Europe/Amsterdam"), Some(Naming::Offset));
        assert_eq!(naming("Asia/Kolkata"), Some(Naming::Offset));
        assert_eq!(naming("Etc/UTC"), Some(Naming::Utc));
    }
}
