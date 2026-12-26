//! `new Date(string)` as Bun parses it, which is V8's date parser
//! (src/date/dateparser-inl.h): the ISO forms, then the "legacy" ones people
//! type (`May 7, 2026 09:00`, `2026/05/07 09:00`, `7 May 2026 9:00 PM EST`).
//! A day past the month's end rolls over (February 30 is March 2).

use crate::tz::{days_from_civil, process_zone};

/// JavaScript's time range: 100,000,000 days either side of 1970.
const MAX_MS: i64 = 8_640_000_000_000_000;

/// The instant a date string names, in ms; `None` is `Invalid Date`. A string
/// without an offset is local time, except a bare `YYYY-MM-DD` (UTC).
pub fn parse(s: &str) -> Option<i64> {
    let (ms, local) = fields(s)?;
    let ms = if local { process_zone().to_utc(ms) } else { ms };
    (ms.abs() <= MAX_MS).then_some(ms)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Token {
    /// Value (nine digits at most) and how many digits were written.
    Number(i64, usize),
    Symbol(u8),
    Space,
    Month(i64),
    /// Hours to add: 0 for am, 12 for pm.
    AmPm(i64),
    /// Offset in hours, and whether it is the one-letter `Z`.
    Zone(i64, bool),
    /// `T`.
    Separator,
    /// Any other word.
    Word,
    /// Anything else, a comment in parentheses included.
    Other,
    End,
}
use Token::*;

fn word(w: &[u8]) -> Token {
    let low: Vec<u8> = w.iter().take(3).map(|b| b | 0x20).collect();
    let months = b"janfebmaraprmayjunjulaugsepoctnovdec";
    if let Some(m) = months.chunks(3).position(|m| m == low) {
        return Month(m as i64 + 1);
    }
    if w.len() > 3 {
        return Word;
    }
    match low.as_slice() {
        b"am" => AmPm(0),
        b"pm" => AmPm(12),
        b"z" => Zone(0, true),
        b"ut" | b"utc" | b"gmt" => Zone(0, false),
        b"edt" => Zone(-4, false),
        b"est" | b"cdt" => Zone(-5, false),
        b"cst" | b"mdt" => Zone(-6, false),
        b"mst" | b"pdt" => Zone(-7, false),
        b"pst" => Zone(-8, false),
        b"t" => Separator,
        _ => Word,
    }
}

fn tokens(s: &str) -> Vec<Token> {
    // Every Unicode blank separates like a space; a NUL ends the input.
    let s: String = s
        .chars()
        .take_while(|c| *c != '\0')
        .map(|c| match c {
            '\u{2028}' | '\u{2029}' => c,
            c if !c.is_ascii() && crate::js::is_space(c) => ' ',
            c => c,
        })
        .collect();
    let b = s.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let run = |f: &dyn Fn(u8) -> bool| b[i..].iter().take_while(|c| f(**c)).count();
        let (token, n) = match b[i] {
            b'0'..=b'9' => {
                let n = run(&|c| c.is_ascii_digit());
                let v = b[i..i + n]
                    .iter()
                    .skip_while(|c| **c == b'0')
                    .take(9)
                    .fold(0, |v, c| v * 10 + i64::from(c - b'0'));
                (Number(v, n), n)
            }
            c @ (b':' | b'-' | b'+' | b'.' | b')') => (Symbol(c), 1),
            b'A'.. => {
                let n = run(&|c| c >= b'A');
                (word(&b[i..i + n]), n)
            }
            b' ' | b'\t' | b'\n' | b'\x0c' | b'\r' => (Space, 1),
            b'(' => {
                let mut depth = 0;
                let n = run(&|_| true);
                let end = (0..n).find(|k| {
                    match b[i + k] {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                });
                (Other, end.map_or(n, |k| k + 1))
            }
            _ => (Other, 1),
        };
        out.push(token);
        i += n;
    }
    out
}

/// What has been read so far.
#[derive(Default)]
struct Parts {
    day: Vec<i64>,
    month: Option<i64>,
    iso: bool,
    time: Vec<i64>,
    /// am / pm.
    half: Option<i64>,
    sign: Option<i64>,
    zone_hour: Option<i64>,
    zone_minute: Option<i64>,
}

struct Scan {
    tokens: Vec<Token>,
    at: usize,
}

impl Scan {
    fn peek(&self) -> Token {
        self.tokens.get(self.at).copied().unwrap_or(End)
    }
    fn next(&mut self) -> Token {
        let t = self.peek();
        self.at += 1;
        t
    }
    fn skip(&mut self, symbol: u8) -> bool {
        let hit = self.peek() == Symbol(symbol);
        self.at += usize::from(hit);
        hit
    }
    /// The next token when it is a `len`-digit number in `lo..=hi`.
    fn fixed(&mut self, len: usize, lo: i64, hi: i64) -> Option<i64> {
        match self.peek() {
            Number(v, n) if n == len && (lo..=hi).contains(&v) => {
                self.at += 1;
                Some(v)
            }
            _ => None,
        }
    }
}

fn millis(v: i64, digits: usize) -> i64 {
    match digits {
        1 => v * 100,
        2 => v * 10,
        3 => v,
        n => v / 10i64.pow(n.min(9) as u32 - 3),
    }
}

/// `ParseES5DateTime`: `Ok(token)` hands the rest to the loose parser starting
/// at `token` (`End` when all was read); `Err` is an invalid date.
fn iso(s: &mut Scan, p: &mut Parts) -> Result<Token, ()> {
    if let sign @ Symbol(c @ (b'+' | b'-')) = s.peek() {
        s.at += 1;
        let Some(year) = s.fixed(6, 0, 999_999) else {
            return Ok(sign);
        };
        if c == b'-' && year == 0 {
            return Ok(sign);
        }
        p.day.push(if c == b'-' { -year } else { year });
    } else if let Some(year) = s.fixed(4, 0, 9999) {
        p.day.push(year);
    } else {
        return Ok(s.next());
    }
    for max in [12, 31] {
        if !s.skip(b'-') {
            break;
        }
        match s.fixed(2, 1, max) {
            Some(n) => p.day.push(n),
            None => return Ok(s.next()),
        }
    }
    if s.peek() == Separator {
        s.at += 1;
        let hour = s.fixed(2, 0, 24).ok_or(())?;
        p.time.push(hour);
        let max = if hour == 24 { 0 } else { 59 };
        if !s.skip(b':') {
            return Err(());
        }
        p.time.push(s.fixed(2, 0, max).ok_or(())?);
        if s.skip(b':') {
            p.time.push(s.fixed(2, 0, max).ok_or(())?);
            if s.skip(b'.') {
                match s.next() {
                    Number(v, n) if v == 0 || hour != 24 => p.time.push(millis(v, n)),
                    _ => return Err(()),
                }
            }
        }
        match s.peek() {
            Zone(0, true) => {
                s.at += 1;
                (p.sign, p.zone_hour, p.zone_minute) = (Some(1), Some(0), Some(0));
            }
            Symbol(c @ (b'+' | b'-')) => {
                s.at += 1;
                p.sign = Some(if c == b'-' { -1 } else { 1 });
                let (h, m) = if let Some(n) = s.fixed(4, 0, 9999) {
                    (n / 100, n % 100)
                } else {
                    let h = s.fixed(2, 0, 23).ok_or(())?;
                    if !s.skip(b':') {
                        return Err(());
                    }
                    (h, s.fixed(2, 0, 59).ok_or(())?)
                };
                if h > 23 || m > 59 {
                    return Err(());
                }
                (p.zone_hour, p.zone_minute) = (Some(h), Some(m));
            }
            _ => {}
        }
        if s.peek() != End {
            return Err(());
        }
    } else if s.peek() != End {
        return Ok(s.next());
    }
    if p.time.is_empty() {
        (p.sign, p.zone_hour, p.zone_minute) = (Some(1), Some(0), Some(0));
    }
    p.iso = true;
    Ok(End)
}

impl Parts {
    /// `TimeComposer::IsExpecting`: `n` fits the next slot after the hour.
    fn expects_time(&self, n: i64) -> bool {
        match self.time.len() {
            1 | 2 => (0..=59).contains(&n),
            3 => (0..=999).contains(&n),
            _ => false,
        }
    }
    fn end_time(&mut self, n: i64) {
        self.time.push(n);
        self.time.resize(4, 0);
    }
    fn expects_zone_minute(&self, n: i64) -> bool {
        self.zone_hour.is_some() && self.zone_minute.is_none() && (0..=59).contains(&n)
    }
}

/// `DateParser::Parse` and the composers: wall-clock ms (offset applied when
/// there is one) and whether it is still local time.
fn fields(text: &str) -> Option<(i64, bool)> {
    let mut s = Scan {
        tokens: tokens(text),
        at: 0,
    };
    let mut p = Parts::default();
    let mut token = iso(&mut s, &mut p).ok()?;
    let mut number_read = !p.day.is_empty();
    while token != End {
        match token {
            Number(n, _) => {
                number_read = true;
                if s.skip(b':') {
                    if s.skip(b':') {
                        if !p.time.is_empty() {
                            return None;
                        }
                        p.time.extend([n, 0]);
                    } else {
                        if p.time.len() == 4 {
                            return None;
                        }
                        p.time.push(n);
                        s.skip(b'.');
                    }
                } else if s.skip(b'.') && p.expects_time(n) {
                    p.time.push(n);
                    let Number(v, digits) = s.next() else {
                        return None;
                    };
                    if p.time.len() < 4 {
                        p.end_time(millis(v, digits));
                    }
                } else if p.expects_zone_minute(n) {
                    p.zone_minute = Some(n);
                } else if p.expects_time(n) {
                    p.end_time(n);
                    let after = s.peek();
                    if !matches!(after, End | Space | Zone(0, true) | Symbol(b'+' | b'-')) {
                        return None;
                    }
                } else {
                    if p.day.len() == 3 {
                        return None;
                    }
                    p.day.push(n);
                    s.skip(b'-');
                }
            }
            AmPm(hours) if !p.time.is_empty() => p.half = Some(hours),
            Month(m) => {
                p.month = Some(m);
                s.skip(b'-');
            }
            Zone(hours, _) if number_read => {
                p.sign = Some(if hours < 0 { -1 } else { 1 });
                (p.zone_hour, p.zone_minute) = (Some(hours.abs()), Some(0));
            }
            // Other words are fine until a number has been read, and must be
            // set off from it.
            AmPm(_) | Zone(..) | Separator | Word => {
                if number_read || matches!(s.peek(), Number(..)) {
                    return None;
                }
            }
            Symbol(c @ (b'+' | b'-'))
                if (p.zone_hour == Some(0) && p.zone_minute == Some(0)) || !p.time.is_empty() =>
            {
                p.sign = Some(if c == b'-' { -1 } else { 1 });
                let (mut n, mut digits) = (0, 0);
                if let Number(v, d) = s.peek() {
                    s.at += 1;
                    (n, digits) = (v, d);
                }
                number_read = true;
                let (h, m) = match digits {
                    _ if s.peek() == Symbol(b':') => (n, None),
                    1 | 2 => (n, Some(0)),
                    3 | 4 => (n / 100, Some(n % 100)),
                    _ => return None,
                };
                (p.zone_hour, p.zone_minute) = (Some(h), m);
            }
            Symbol(b'+' | b'-' | b')') if number_read => return None,
            _ => {}
        }
        token = s.next();
    }
    compose(p)
}

fn compose(mut p: Parts) -> Option<(i64, bool)> {
    let is_day = |n: i64| (1..=31).contains(&n);
    let given = p.day.len();
    if given == 0 {
        return None;
    }
    p.day.resize(3, 1);
    let d = &p.day;
    let (mut y, m, d) = match p.month {
        // A year alone or first: year, month, day. Else month, day, year.
        None if p.iso || !is_day(d[0]) => (d[0], d[1], d[2]),
        None => (d[2], d[0], d[1]),
        Some(m) if !is_day(d[0]) => (d[0], m, d[1]),
        Some(m) => (d[1], m, d[0]),
    };
    if !p.iso {
        y += match y {
            0..=49 => 2000,
            50..=99 => 1900,
            _ => 0,
        };
    }
    if !(1..=12).contains(&m) || !is_day(d) || y.abs() > 1_000_000 {
        return None;
    }
    p.time.resize(4, 0);
    let [mut hh, mm, ss, ms] = p.time[..] else {
        return None;
    };
    if let Some(half) = p.half {
        if hh > 12 {
            return None;
        }
        hh = hh % 12 + half;
    }
    if (hh > 23 || mm > 59 || ss > 59 || ms > 999) && (hh, mm, ss, ms) != (24, 0, 0, 0) {
        return None;
    }
    let wall = ((days_from_civil(y, m, d) * 24 + hh) * 60 + mm) * 60_000 + ss * 1000 + ms;
    let Some(sign) = p.sign else {
        return Some((wall, true));
    };
    let secs = p.zone_hour.unwrap_or(0) * 3600 + p.zone_minute.unwrap_or(0) * 60;
    Some((wall - sign * secs * 1000, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (ms, needs the local zone), checked against Bun.
    #[test]
    fn the_spellings_people_type() {
        let p = fields;
        let nine = 1_778_144_400_000; // 2026-05-07T09:00Z
        for s in [
            "2026-05-07T09:00",
            "2026-05-07 9:00",
            "May 7, 2026 09:00",
            "7 May 2026 09:00",
            "Thu, 07-May-26 9:00 am",
            "Thursday May 7 9:00 2026",
            "2026/05/07 09:00",
            "5/7/2026 9:00 AM",
            "May 7, 2026 (a comment) 9:00:00",
        ] {
            assert_eq!(p(s), Some((nine, true)), "{s}");
        }
        for s in [
            "2026-05-07T09:00Z",
            "2026-05-07T11:00+0200",
            "2026-05-07 11:00 +02:00",
            "Thu, 07 May 2026 05:00 EDT",
            "7 May 2026 9:00 GMT",
        ] {
            assert_eq!(p(s), Some((nine, false)), "{s}");
        }
        for s in [
            "",
            "whenever",
            "tomorrow 9am",
            "2026-05-07T9:00",
            "2026-13-01",
            "2026-05-07T25:00:00Z",
            "2026-05-07-",
            "7 May 2026 13:00 PM",
            "2026-05-07T09:00 é",
        ] {
            assert_eq!(p(s), None, "{s}");
        }
    }
}
