//! Named-zone wall-clock arithmetic from the system's TZif files.
//!
//! `src/lib/cronSchedule.ts` evaluates cron in an IANA zone with
//! `cron-parser`, which does its arithmetic through Luxon (ICU). The two
//! answers that matter — where an instant lands on the wall clock in a zone,
//! and where a wall-clock time lands on the UTC timeline — are computed here
//! from the zone's own TZif file (the same data ICU and the C library read).
//!
//! Rust answers only what it can prove, and `None` (the command goes to
//! TypeScript) otherwise:
//!
//! - the zone must be a plain IANA name with a TZif file under
//!   `/usr/share/zoneinfo` (or `TZDIR`);
//! - the instant asked about must be inside the file's explicit transitions
//!   (2026-2037 for the fleet's zones). Past the last transition the file's
//!   POSIX rule takes over, and this reader does not implement it;
//! - a wall-clock time in a DST gap or overlap resolves the way Luxon and V8
//!   both do (checked against both): in an overlap the earlier instant, in a
//!   gap the instant the pre-transition offset gives (the wall clock jumps
//!   forward by the gap).

use std::collections::HashMap;
use std::path::PathBuf;

/// One TZif file, parsed down to its transition table.
#[derive(Debug, Clone)]
pub struct Zone {
    /// Transition instants, UTC seconds, ascending.
    transitions: Vec<i64>,
    /// Index into `types` for each transition (same length).
    indices: Vec<u8>,
    /// (utc offset in seconds, is-dst).
    types: Vec<(i64, bool)>,
    /// The zone's first defined type, used before the first transition.
    first: usize,
}

fn read_u32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

fn read_i32(b: &[u8], o: usize) -> Option<i32> {
    Some(i32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

fn read_i64(b: &[u8], o: usize) -> Option<i64> {
    Some(i64::from_be_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// Header counts and the block length for one version.
fn header(b: &[u8], o: usize) -> Option<(u8, [usize; 6], usize)> {
    if b.get(o..o + 4)? != b"TZif" {
        return None;
    }
    let ver = *b.get(o + 4)?;
    let c: Vec<usize> = (0..6)
        .map(|i| read_u32(b, o + 20 + i * 4).map(|n| n as usize))
        .collect::<Option<Vec<_>>>()?;
    let [isut, isstd, leap, timecnt, typecnt, charcnt] = [c[0], c[1], c[2], c[3], c[4], c[5]];
    // The header is 44 bytes; the data block follows.
    let len = 44 + timecnt * 4 + timecnt + typecnt * 6 + charcnt + leap * 8 + isstd + isut;
    Some((ver, [isut, isstd, leap, timecnt, typecnt, charcnt], len))
}

impl Zone {
    /// Load a zone by IANA name from the system's zoneinfo directory.
    pub fn load(name: &str) -> Option<Zone> {
        if !plain_name(name) {
            return None;
        }
        for dir in zone_dirs() {
            let path: PathBuf = dir.join(name);
            if let Ok(b) = std::fs::read(&path) {
                return Zone::parse(&b);
            }
        }
        None
    }

    pub fn parse(b: &[u8]) -> Option<Zone> {
        let (ver, c1, len) = header(b, 0)?;
        // v2/v3/v4 files carry a second, 64-bit block; use it when present.
        let (base, c, wide) = if matches!(ver, b'2' | b'3' | b'4' | b'5') {
            let (_v, c, _len) = header(b, len)?;
            (len + 44, c, true)
        } else {
            (44, c1, false)
        };
        let timecnt = c[3];
        let typecnt = c[4];
        if timecnt == 0 || typecnt == 0 {
            return None;
        }
        let mut transitions = Vec::with_capacity(timecnt);
        let mut indices = Vec::with_capacity(timecnt);
        for i in 0..timecnt {
            let t = if wide {
                read_i64(b, base + i * 8)?
            } else {
                i64::from(read_i32(b, base + i * 4)?)
            };
            transitions.push(t);
        }
        let idx_at = base + if wide { timecnt * 8 } else { timecnt * 4 };
        for i in 0..timecnt {
            indices.push(*b.get(idx_at + i)?);
        }
        let types_at = idx_at + timecnt;
        let mut types = Vec::with_capacity(typecnt);
        for i in 0..typecnt {
            let off = read_i32(b, types_at + i * 6)?;
            let isdst = *b.get(types_at + i * 6 + 4)? != 0;
            types.push((i64::from(off), isdst));
        }
        // Monotonic transitions and indices in range are the file's own promise.
        if transitions.windows(2).any(|w| w[0] >= w[1]) {
            return None;
        }
        if indices.iter().any(|&i| usize::from(i) >= typecnt) {
            return None;
        }
        let first = types.iter().position(|t| !t.1).unwrap_or(0);
        Some(Zone {
            transitions,
            indices,
            types,
            first,
        })
    }

    /// The UTC offset (seconds east) in effect at `utc_ms`, or `None` when
    /// the instant is outside the file's explicit transitions.
    pub fn offset_at(&self, utc_ms: i64) -> Option<i64> {
        let secs = utc_ms.div_euclid(1000);
        let last = *self.transitions.last()?;
        if secs >= last {
            return None;
        }
        let i = match self.transitions.binary_search(&secs) {
            Ok(i) => i,
            Err(0) => {
                // Before the first transition: the first standard type.
                return Some(self.types[self.first].0 * 1000);
            }
            Err(i) => i - 1,
        };
        Some(self.types[usize::from(self.indices[i])].0 * 1000)
    }

    /// Whether a DST transition instant lies in `(from_ms, to_ms]`.
    ///
    /// The cron search hands a day to TypeScript when a transition is near it:
    /// cron-parser's skipped/repeated-hour rules are subtle, and the port does
    /// not reproduce them.
    pub fn has_transition_between(&self, from_ms: i64, to_ms: i64) -> bool {
        let a = from_ms.div_euclid(1000);
        let b = to_ms.div_euclid(1000);
        let i = match self.transitions.binary_search(&a) {
            Ok(i) => i + 1,
            Err(i) => i,
        };
        self.transitions.get(i).is_some_and(|&t| t <= b)
    }

    /// Wall-clock fields of an instant (year, month 1-12, day, hour, minute,
    /// second, weekday 0=Sunday).
    pub fn local_of(&self, utc_ms: i64) -> Option<Local> {
        let off = self.offset_at(utc_ms)?;
        let l = utc_ms + off;
        let days = l.div_euclid(86_400_000);
        let rem = l.rem_euclid(86_400_000);
        let (y, m, d) = civil_from_days(days);
        Some(Local {
            year: y,
            month: m,
            day: d,
            hour: (rem / 3_600_000) as u32,
            minute: (rem / 60_000 % 60) as u32,
            second: (rem / 1000 % 60) as u32,
            millis: (rem % 1000) as u32,
            weekday: (days + 4).rem_euclid(7) as u32,
            offset_ms: off,
        })
    }

    /// The UTC instant a wall-clock time names, in this zone.
    ///
    /// In a DST overlap the earlier instant; in a gap the pre-transition
    /// offset's instant (the wall clock runs on by the gap) — the resolution
    /// Luxon and V8 agree on. `None` when the zone's data does not cover the
    /// answer.
    #[allow(clippy::too_many_arguments)]
    pub fn to_utc(
        &self,
        y: i64,
        m: i64,
        d: i64,
        hh: i64,
        mm: i64,
        ss: i64,
        ms: i64,
    ) -> Option<i64> {
        if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 59 {
            return None;
        }
        let wall =
            days_from_civil(y, m, d) * 86_400_000 + hh * 3_600_000 + mm * 60_000 + ss * 1000 + ms;
        // The offsets on either side of the wall clock.
        let before = self.offset_at(wall - 86_400_000)?;
        let after = self.offset_at(wall + 86_400_000)?;
        let mut valid: Vec<i64> = vec![];
        for off in [before, after] {
            let t = wall - off;
            if self.offset_at(t) == Some(off) && !valid.contains(&t) {
                valid.push(t);
            }
        }
        match valid.len() {
            1 => Some(valid[0]),
            // Overlap: the earlier instant.
            2 => valid.into_iter().min(),
            // Gap: the pre-transition offset.
            _ => Some(wall - before),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Local {
    pub year: i64,
    pub month: i64,
    pub day: i64,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millis: u32,
    pub weekday: u32,
    pub offset_ms: i64,
}

fn zone_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![];
    if let Some(d) = std::env::var_os("TZDIR") {
        dirs.push(PathBuf::from(d));
    }
    dirs.push(PathBuf::from("/usr/share/zoneinfo"));
    if cfg!(target_os = "macos") {
        dirs.push(PathBuf::from("/var/db/timezone/zoneinfo"));
    }
    dirs
}

/// A plain IANA zone name (`Europe/Amsterdam`, `UTC`, `Etc/GMT+1`).
pub fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('/').all(|p| {
            !p.is_empty()
                && !p.starts_with('.')
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-+".contains(&b))
        })
}

/// The host's zone name, as `Intl.DateTimeFormat().resolvedOptions().timeZone`
/// reports it — the `/etc/localtime` link or `/etc/timezone` text on Linux,
/// the `/var/db/timezone/zoneinfo` link on macOS.
pub fn host_zone_name() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(link) = std::fs::read_link("/etc/localtime") {
            if let Some((_, name)) = link.to_str().and_then(|s| s.rsplit_once("zoneinfo/")) {
                if plain_name(name) {
                    return Some(name.to_string());
                }
            }
        }
        if let Ok(text) = std::fs::read_to_string("/etc/timezone") {
            let name = text.trim();
            if plain_name(name) {
                return Some(name.to_string());
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let link = std::fs::read_link("/var/db/timezone/zoneinfo/./localtime")
            .or_else(|_| std::fs::read_link("/etc/localtime"))
            .ok()?;
        let (_, name) = link.to_str()?.rsplit_once("zoneinfo/")?;
        plain_name(name).then(|| name.to_string())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// The zone a process-local wall clock is read in, by name — `TZ` when it
/// names a zone, else the `/etc/localtime` link (Linux).
pub fn process_zone() -> Option<Zone> {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.strip_prefix(':').unwrap_or(&tz);
        return Zone::load(tz);
    }
    #[cfg(target_os = "linux")]
    {
        let link = std::fs::read_link("/etc/localtime").ok()?;
        let link = link.to_str()?;
        let (_, name) = link.rsplit_once("zoneinfo/")?;
        Zone::load(name)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Cached zones by name, for the cron search.
pub fn load_cached(name: &str) -> Option<&'static Zone> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Option<&'static Zone>>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = cache.lock().ok()?;
    if let Some(z) = guard.get(name) {
        return *z;
    }
    let z: Option<&'static Zone> =
        Zone::load(name).map(|z| Box::leak(Box::new(z)) as &'static Zone);
    guard.insert(name.to_string(), z);
    z
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ams() -> Zone {
        Zone::load("Europe/Amsterdam").expect("Europe/Amsterdam zoneinfo")
    }

    #[test]
    fn offsets_follow_dst() {
        let z = ams();
        // 2026-01-10T00:00Z → CET (+1h); 2026-07-10T00:00Z → CEST (+2h).
        assert_eq!(z.offset_at(1_768_003_200_000), Some(3_600_000));
        assert_eq!(z.offset_at(1_783_641_600_000), Some(7_200_000));
    }

    #[test]
    fn wall_clock_in_a_gap_jumps_forward() {
        let z = ams();
        // 2026-03-29 02:30 local does not exist: 01:30Z (03:30 CEST), as V8 and Luxon answer.
        assert_eq!(z.to_utc(2026, 3, 29, 2, 30, 0, 0), Some(1_774_747_800_000));
        assert_eq!(z.to_utc(2026, 3, 29, 2, 0, 0, 0), Some(1_774_746_000_000));
        assert_eq!(z.to_utc(2026, 3, 29, 3, 0, 0, 0), Some(1_774_746_000_000));
    }

    #[test]
    fn overlap_picks_the_earlier_instant() {
        let z = ams();
        // 2026-10-25 02:30 local happens twice; V8 (and Luxon) answer 00:30Z.
        assert_eq!(z.to_utc(2026, 10, 25, 2, 30, 0, 0), Some(1_792_888_200_000));
        assert_eq!(z.to_utc(2026, 10, 25, 2, 0, 0, 0), Some(1_792_886_400_000));
    }

    #[test]
    fn local_of_round_trips() {
        let z = ams();
        let l = z.local_of(1_774_747_800_000).unwrap();
        assert_eq!(
            (l.year, l.month, l.day, l.hour, l.minute),
            (2026, 3, 29, 3, 30)
        );
        assert_eq!(l.weekday, 0);
        assert_eq!(l.offset_ms, 7_200_000);
    }
}
