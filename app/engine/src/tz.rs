//! Named-zone wall-clock arithmetic from the system's TZif files.
//!
//! `src/lib/cronSchedule.ts` evaluates cron in an IANA zone with
//! `cron-parser`, which does its arithmetic through Luxon (ICU). The two
//! answers that matter — where an instant lands on the wall clock in a zone,
//! and where a wall-clock time lands on the UTC timeline — are computed here
//! from the zone's own TZif file (the same data ICU and the C library read).
//!
//! A zone is read from the system's zoneinfo directory when there is one, and
//! from the copy of the IANA database built into the binary otherwise (Windows
//! has none). Past the last listed transition the file's POSIX rule decides,
//! so "slim" zoneinfo files and years after 2037 are covered.
//!
//! A wall-clock time in a DST gap or overlap resolves the way Luxon and
//! JavaScript both do: in an overlap the earlier instant, in a gap the instant
//! the pre-transition offset gives (the wall clock jumps forward by the gap).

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
    /// The rule after the last transition (the file's footer).
    rule: Option<Rule>,
}

/// A POSIX `TZ` rule, `CET-1CEST,M3.5.0,M10.5.0/3`. Offsets are seconds east.
#[derive(Debug, Clone, PartialEq)]
struct Rule {
    std: i64,
    dst: Option<(i64, Change, Change)>,
}

/// When a rule switches: a day of the year and a local time in seconds.
#[derive(Debug, Clone, PartialEq)]
struct Change {
    day: Day,
    time: i64,
}

#[derive(Debug, Clone, PartialEq)]
enum Day {
    /// `Mm.w.d`: weekday `d` of week `w` (5 = last) of month `m`.
    Month(i64, i64, i64),
    /// `Jn`: 1-365, February 29 is never counted.
    Julian(i64),
    /// `n`: 0-365, February 29 counts.
    Zero(i64),
}

impl Change {
    /// The switch in year `y`, as local seconds since the epoch.
    fn local_secs(&self, y: i64) -> i64 {
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let day = match self.day {
            Day::Zero(n) => days_from_civil(y, 1, 1) + n,
            Day::Julian(n) => days_from_civil(y, 1, 1) + n - 1 + i64::from(leap && n >= 60),
            Day::Month(m, w, d) => {
                let first = days_from_civil(y, m, 1);
                let mut day = first + (d - (first + 4)).rem_euclid(7) + (w - 1) * 7;
                let next = if m == 12 {
                    days_from_civil(y + 1, 1, 1)
                } else {
                    days_from_civil(y, m + 1, 1)
                };
                while day >= next {
                    day -= 7;
                }
                day
            }
        };
        day * 86_400 + self.time
    }
}

impl Rule {
    fn parse(s: &str) -> Option<Rule> {
        let mut c = Cursor(s.as_bytes());
        c.name()?;
        let std = -c.time()?;
        if c.0.is_empty() {
            return Some(Rule { std, dst: None });
        }
        c.name()?;
        let off = if c.0.first() == Some(&b',') {
            std + 3600
        } else {
            -c.time()?
        };
        let start = c.change()?;
        let end = c.change()?;
        c.0.is_empty().then_some(Rule {
            std,
            dst: Some((off, start, end)),
        })
    }

    /// (offset seconds, is-dst) at a UTC second.
    fn at(&self, secs: i64) -> (i64, bool) {
        let Some((off, start, end)) = &self.dst else {
            return (self.std, false);
        };
        let (y, _, _) = civil_from_days((secs + self.std).div_euclid(86_400));
        let a = start.local_secs(y) - self.std;
        let b = end.local_secs(y) - off;
        let dst = if a < b {
            a <= secs && secs < b
        } else {
            !(b <= secs && secs < a)
        };
        if dst {
            (*off, true)
        } else {
            (self.std, false)
        }
    }
}

struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn eat(&mut self, b: u8) -> bool {
        let hit = self.0.first() == Some(&b);
        if hit {
            self.0 = &self.0[1..];
        }
        hit
    }
    fn name(&mut self) -> Option<()> {
        let n = if self.0.first() == Some(&b'<') {
            self.0.iter().position(|b| *b == b'>')? + 1
        } else {
            self.0
                .iter()
                .take_while(|b| b.is_ascii_alphabetic())
                .count()
        };
        self.0 = &self.0[n..];
        (n >= 3).then_some(())
    }
    fn num(&mut self) -> Option<i64> {
        let n = self.0.iter().take_while(|b| b.is_ascii_digit()).count();
        let v = std::str::from_utf8(&self.0[..n]).ok()?.parse().ok()?;
        self.0 = &self.0[n..];
        Some(v)
    }
    /// `[+-]hh[:mm[:ss]]`, in seconds.
    fn time(&mut self) -> Option<i64> {
        let neg = self.eat(b'-');
        if !neg {
            self.eat(b'+');
        }
        let mut v = self.num()? * 3600;
        if self.eat(b':') {
            v += self.num()? * 60;
            if self.eat(b':') {
                v += self.num()?;
            }
        }
        Some(if neg { -v } else { v })
    }
    /// `,date[/time]`.
    fn change(&mut self) -> Option<Change> {
        if !self.eat(b',') {
            return None;
        }
        let day = if self.eat(b'M') {
            let m = self.num()?;
            let w = self.eat(b'.').then(|| self.num())??;
            let d = self.eat(b'.').then(|| self.num())??;
            if !(1..=12).contains(&m) || !(1..=5).contains(&w) || d > 6 {
                return None;
            }
            Day::Month(m, w, d)
        } else if self.eat(b'J') {
            Day::Julian(self.num()?)
        } else {
            Day::Zero(self.num()?)
        };
        let time = if self.eat(b'/') { self.time()? } else { 7200 };
        Some(Change { day, time })
    }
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
    /// UTC, the last-resort zone.
    pub fn utc() -> Zone {
        Zone {
            transitions: vec![],
            indices: vec![],
            types: vec![(0, false)],
            first: 0,
            rule: None,
        }
    }

    /// Load a zone by IANA name: the system's zoneinfo, else the built-in copy
    /// (which also takes a name in any case, as `Intl` does).
    pub fn load(name: &str) -> Option<Zone> {
        if !plain_name(name) {
            return None;
        }
        for dir in zone_dirs() {
            let path: PathBuf = dir.join(name);
            if let Ok(b) = std::fs::read(&path) {
                if let Some(z) = Zone::parse(&b) {
                    return Some(z);
                }
            }
        }
        Zone::built_in(name)
    }

    /// The copy of the IANA database in this binary.
    pub fn built_in(name: &str) -> Option<Zone> {
        Zone::parse(jiff_tzdb::get(name)?.1)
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
        if typecnt == 0 {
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
        // The footer after the 64-bit block: "\n<rule>\n".
        let rule = if wide {
            let at = types_at + typecnt * 6 + c[5] + c[2] * 12 + c[1] + c[0];
            b.get(at..)
                .and_then(|f| f.strip_prefix(b"\n"))
                .and_then(|f| f.split(|x| *x == b'\n').next())
                .and_then(|f| std::str::from_utf8(f).ok())
                .and_then(Rule::parse)
        } else {
            None
        };
        Some(Zone {
            transitions,
            indices,
            types,
            first,
            rule,
        })
    }

    /// (UTC offset in ms, is-dst) in effect at `utc_ms`.
    fn at(&self, utc_ms: i64) -> (i64, bool) {
        let secs = utc_ms.div_euclid(1000);
        let (off, dst) = match self.transitions.binary_search(&secs) {
            Err(0) if self.rule.is_none() || !self.transitions.is_empty() => {
                // Before the first transition: the first standard type.
                self.types[self.first]
            }
            Ok(i) | Err(i) if i >= self.transitions.len() && self.rule.is_some() => {
                self.rule.as_ref().map_or((0, false), |r| r.at(secs))
            }
            Ok(i) => self.types[usize::from(self.indices[i])],
            Err(i) => self.types[usize::from(self.indices[i - 1])],
        };
        (off * 1000, dst)
    }

    /// The UTC offset (ms east) in effect at `utc_ms`.
    pub fn offset_at(&self, utc_ms: i64) -> i64 {
        self.at(utc_ms).0
    }

    /// Whether daylight saving time is in effect at `utc_ms`.
    pub fn is_dst_at(&self, utc_ms: i64) -> bool {
        self.at(utc_ms).1
    }

    /// Wall-clock fields of an instant (year, month 1-12, day, hour, minute,
    /// second, weekday 0=Sunday).
    pub fn local_of(&self, utc_ms: i64) -> Local {
        let off = self.offset_at(utc_ms);
        let l = utc_ms + off;
        let days = l.div_euclid(86_400_000);
        let rem = l.rem_euclid(86_400_000);
        let (y, m, d) = civil_from_days(days);
        Local {
            year: y,
            month: m,
            day: d,
            hour: (rem / 3_600_000) as u32,
            minute: (rem / 60_000 % 60) as u32,
            second: (rem / 1000 % 60) as u32,
            millis: (rem % 1000) as u32,
            weekday: (days + 4).rem_euclid(7) as u32,
            offset_ms: off,
        }
    }

    /// The UTC instant a wall-clock time names, in this zone.
    ///
    /// `wall` is the wall clock read as if it were UTC, in ms. In a DST overlap
    /// the earlier instant; in a gap the pre-transition offset's instant (the
    /// wall clock runs on by the gap) — the resolution Luxon and JavaScript
    /// agree on.
    pub fn to_utc(&self, wall: i64) -> i64 {
        // The offsets on either side of the wall clock.
        let before = self.offset_at(wall - 86_400_000);
        let after = self.offset_at(wall + 86_400_000);
        [before, after]
            .into_iter()
            .filter(|off| self.offset_at(wall - off) == *off)
            .map(|off| wall - off)
            .min()
            .unwrap_or(wall - before)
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

/// The zone this process's local times are in, as JavaScript picks it: `TZ`
/// when it is set (an unknown name reads as UTC), else the host's zone.
pub fn process_zone_name() -> String {
    match std::env::var("TZ") {
        Ok(tz) => {
            let name = tz.strip_prefix(':').unwrap_or(&tz);
            if load_cached(name).is_some() {
                name.to_string()
            } else {
                "UTC".into()
            }
        }
        Err(_) => host_zone_name().unwrap_or_else(|| "UTC".into()),
    }
}

/// [`process_zone_name`], loaded.
pub fn process_zone() -> &'static Zone {
    static UTC: std::sync::OnceLock<Zone> = std::sync::OnceLock::new();
    load_cached(&process_zone_name()).unwrap_or_else(|| UTC.get_or_init(Zone::utc))
}

/// The host's own zone, `TZ` aside.
fn host_zone_name() -> Option<String> {
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| find_host_zone().filter(|n| load_cached(n).is_some()))
        .clone()
}

/// The `/etc/localtime` link, else `/etc/timezone`, else the zone whose file
/// `/etc/localtime` is a copy of (containers).
#[cfg(unix)]
fn find_host_zone() -> Option<String> {
    let linked = std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|l| Some(l.to_str()?.rsplit_once("zoneinfo/")?.1.to_string()));
    if linked.as_deref().is_some_and(plain_name) {
        return linked;
    }
    if let Ok(text) = std::fs::read_to_string("/etc/timezone") {
        let name = text.trim();
        if plain_name(name) {
            return Some(name.to_string());
        }
    }
    let copy = std::fs::read("/etc/localtime").ok()?;
    jiff_tzdb::available()
        .find(|name| {
            zone_dirs()
                .iter()
                .any(|d| std::fs::read(d.join(name)).is_ok_and(|b| b == copy))
        })
        .map(str::to_string)
}

#[cfg(windows)]
fn find_host_zone() -> Option<String> {
    iana_time_zone::get_timezone().ok()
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

pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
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

    fn wall(y: i64, m: i64, d: i64, hh: i64, mm: i64) -> i64 {
        (days_from_civil(y, m, d) * 1440 + hh * 60 + mm) * 60_000
    }

    #[test]
    fn offsets_follow_dst() {
        let z = ams();
        // 2026-01-10T00:00Z → CET (+1h); 2026-07-10T00:00Z → CEST (+2h).
        assert_eq!(z.offset_at(1_768_003_200_000), 3_600_000);
        assert_eq!(z.offset_at(1_783_641_600_000), 7_200_000);
        assert!(z.is_dst_at(1_783_641_600_000) && !z.is_dst_at(1_768_003_200_000));
    }

    #[test]
    fn wall_clock_in_a_gap_jumps_forward() {
        let z = ams();
        // 2026-03-29 02:30 local does not exist: 01:30Z (03:30 CEST).
        assert_eq!(z.to_utc(wall(2026, 3, 29, 2, 30)), 1_774_747_800_000);
        assert_eq!(z.to_utc(wall(2026, 3, 29, 2, 0)), 1_774_746_000_000);
        assert_eq!(z.to_utc(wall(2026, 3, 29, 3, 0)), 1_774_746_000_000);
    }

    #[test]
    fn overlap_picks_the_earlier_instant() {
        let z = ams();
        // 2026-10-25 02:30 local happens twice; JavaScript answers 00:30Z.
        assert_eq!(z.to_utc(wall(2026, 10, 25, 2, 30)), 1_792_888_200_000);
        assert_eq!(z.to_utc(wall(2026, 10, 25, 2, 0)), 1_792_886_400_000);
    }

    #[test]
    fn local_of_round_trips() {
        let l = ams().local_of(1_774_747_800_000);
        assert_eq!(
            (l.year, l.month, l.day, l.hour, l.minute),
            (2026, 3, 29, 3, 30)
        );
        assert_eq!(l.weekday, 0);
        assert_eq!(l.offset_ms, 7_200_000);
    }

    /// Every built-in zone parses, and its footer rule continues the listed
    /// transitions: the years 2030-2037 are explicit in the system's files and
    /// a rule in the built-in ones, so the two must agree there.
    #[test]
    fn the_built_in_zones_agree_with_the_system() {
        let mut compared = 0;
        for name in jiff_tzdb::available() {
            let z = Zone::built_in(name).unwrap_or_else(|| panic!("{name}"));
            assert!(z.rule.is_some(), "{name} has no footer rule");
            if name != "Europe/Amsterdam" && name != "America/New_York" {
                continue;
            }
            let Some(sys) = std::fs::read(format!("/usr/share/zoneinfo/{name}"))
                .ok()
                .and_then(|b| Zone::parse(&b))
            else {
                continue;
            };
            for h in 0..24 * 365 * 12 {
                let t = 1_893_456_000_000 + h * 3_600_000; // from 2030-01-01
                assert_eq!(z.at(t), sys.at(t), "{name} at {t}");
            }
            compared += 1;
        }
        // A host without the system tables has nothing to compare against.
        let tables = std::path::Path::new("/usr/share/zoneinfo/UTC").exists();
        assert!(!tables || compared == 2, "{compared}");
    }

    #[test]
    fn footer_rules_cover_odd_shapes() {
        let at = |rule: &str, iso: &str| {
            Rule::parse(rule)
                .unwrap()
                .at(crate::js::parse_iso(iso).unwrap() as i64 / 1000)
        };
        // Southern hemisphere: DST spans the new year.
        let syd = "AEST-10AEDT,M10.1.0,M4.1.0/3";
        assert_eq!(at(syd, "2040-01-01T00:00:00Z"), (39_600, true));
        assert_eq!(at(syd, "2040-07-01T00:00:00Z"), (36_000, false));
        // Quoted names, half hours, a negative switch time.
        assert_eq!(at("<+0545>-5:45", "2040-07-01T00:00:00Z"), (20_700, false));
        let nuuk = "<-02>2<-01>,M3.5.0/-1,M10.5.0/0";
        assert_eq!(at(nuuk, "2040-07-01T00:00:00Z"), (-3600, true));
        // Julian days skip February 29; zero-based days count it.
        let j = Change {
            day: Day::Julian(60),
            time: 0,
        };
        assert_eq!(j.local_secs(2028), days_from_civil(2028, 3, 1) * 86_400);
        let n = Change {
            day: Day::Zero(59),
            time: 0,
        };
        assert_eq!(n.local_secs(2028), days_from_civil(2028, 2, 29) * 86_400);
        for bad in ["", "CET", "CET-1CEST,M13.1.0,M4.1.0", "CET-1CEST,M3.5.0"] {
            assert_eq!(Rule::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn names_load_in_any_case_and_nonsense_does_not() {
        assert!(Zone::load("europe/amsterdam").is_some());
        assert!(Zone::load("UTC").is_some());
        for bad in ["", "Bogus/Zone", "../etc/passwd", "CET-1CEST"] {
            assert!(Zone::load(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn this_host_has_a_zone() {
        assert!(load_cached(&process_zone_name()).is_some());
    }
}
