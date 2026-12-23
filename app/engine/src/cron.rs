//! Cron expressions (src/lib/cronSchedule.ts, i.e. cron-parser 5.5.0 over
//! Luxon): the parser with its error texts, and the search for the next fire.
//!
//! The search is cron-parser's own, step for step, because its answers around
//! a clock change come out of those steps: a fire in the skipped hour moves to
//! the next one, the repeated hour fires once.

use crate::tz::{days_from_civil, Zone};

type Res<T> = Result<T, String>;

/// One parsed value: a number, or the `L` ("last") forms.
#[derive(Debug, Clone, PartialEq)]
enum Val {
    Num(i64),
    Last(String),
}

/// `CronField`: sorted values and what the raw text said.
#[derive(Debug, Clone)]
struct Field {
    values: Vec<Val>,
    wildcard: bool,
    last: bool,
}

impl Field {
    fn nums(&self) -> impl DoubleEndedIterator<Item = i64> + '_ {
        self.values.iter().filter_map(|v| match v {
            Val::Num(n) => Some(*n),
            Val::Last(_) => None,
        })
    }
    fn has(&self, n: i64) -> bool {
        self.nums().any(|v| v == n)
    }
    fn after(&self, n: i64) -> Option<i64> {
        self.nums().find(|v| *v > n)
    }
    fn min(&self) -> i64 {
        self.nums().next().unwrap_or(0)
    }
}

struct Unit {
    /// cron-parser's class name, part of its error texts.
    name: &'static str,
    min: i64,
    max: i64,
    /// Takes `L`.
    last: bool,
    /// Takes month and weekday names.
    names: bool,
}

const fn unit(name: &'static str, min: i64, max: i64, last: bool, names: bool) -> Unit {
    Unit {
        name,
        min,
        max,
        last,
        names,
    }
}

const SECOND: Unit = unit("CronSecond", 0, 59, false, false);
const MINUTE: Unit = unit("CronMinute", 0, 59, false, false);
const HOUR: Unit = unit("CronHour", 0, 23, false, false);
const DOM: Unit = unit("CronDayOfMonth", 1, 31, true, false);
const MONTH: Unit = unit("CronMonth", 1, 12, false, true);
const DOW: Unit = unit("CronDayOfWeek", 0, 7, true, true);

const PREDEFINED: [(&str, &str); 10] = [
    ("@yearly", "0 0 0 1 1 *"),
    ("@annually", "0 0 0 1 1 *"),
    ("@monthly", "0 0 0 1 * *"),
    ("@weekly", "0 0 0 * * 0"),
    ("@daily", "0 0 0 * * *"),
    ("@hourly", "0 0 * * * *"),
    ("@minutely", "0 * * * * *"),
    ("@secondly", "* * * * * *"),
    ("@weekdays", "0 0 0 * * 1-5"),
    ("@weekends", "0 0 0 * * 0,6"),
];

/// A parsed expression.
#[derive(Debug, Clone)]
pub struct Cron {
    second: Field,
    minute: Field,
    hour: Field,
    dom: Field,
    month: Field,
    dow: Field,
    /// `5#2`: only the nth such weekday of the month.
    nth: Option<i64>,
}

/// JavaScript `parseInt(s, 10)`; `None` is NaN.
fn parse_int(s: &str) -> Option<i64> {
    let t = crate::js::trim(s);
    let (neg, t) = match t.strip_prefix('-') {
        Some(t) => (true, t),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let n = t.bytes().take_while(u8::is_ascii_digit).count();
    // Longer than any range or step can use; the size alone decides.
    let v: i64 = if n > 15 {
        999_999_999_999_999
    } else {
        t[..n].parse().ok()?
    };
    Some(if neg { -v } else { v })
}

fn shown(n: Option<i64>) -> String {
    n.map_or("NaN".into(), |n| n.to_string())
}

/// The names in a month or weekday field, as their numbers.
fn resolve_names(value: &str) -> Res<String> {
    const MONTHS: &str = "janfebmaraprmayjunjulaugsepoctnovdec";
    const DAYS: &str = "sunmontuewedthufrisat";
    let c: Vec<char> = value.chars().collect();
    let (mut out, mut i) = (String::new(), 0);
    while i < c.len() {
        let word: String = c[i..].iter().take(3).collect();
        if word.len() == 3 && word.bytes().all(|b| b.is_ascii_alphabetic()) {
            let w = word.to_ascii_lowercase();
            let at = |list: &str| list.as_bytes().chunks(3).position(|n| n == w.as_bytes());
            let n = at(MONTHS).map(|n| n + 1).or_else(|| at(DAYS));
            let n = n.ok_or(format!("Validation error, cannot resolve alias \"{w}\""))?;
            out.push_str(&n.to_string());
            i += 3;
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// `H`, `H(a-b)`, `H/n`, `H(a-b)/n`: a value picked at random per parse.
fn resolve_hashed(value: &str, u: &Unit) -> Res<String> {
    if !value.contains('H') {
        return Ok(value.to_string());
    }
    let r: f64 = rand::random();
    let re = regex::Regex::new(r"H(?:\((\d+)-(\d+)\))?(?:/(\d+))?").map_err(|e| e.to_string())?;
    let (mut out, mut from) = (String::new(), 0);
    for m in re.captures_iter(value) {
        let all = m.get(0).expect("group 0");
        out.push_str(&value[from..all.start()]);
        from = all.end();
        let n = |i: usize| m.get(i).and_then(|g| parse_int(g.as_str()));
        let (lo, hi) = (n(1).unwrap_or(u.min), n(2).unwrap_or(u.max));
        if lo > hi {
            return Err(format!("Invalid range: {lo}-{hi}, min > max"));
        }
        match n(3) {
            None => out.push_str(&((r * (hi - lo + 1) as f64) as i64 + lo).to_string()),
            Some(0) => return Err("Invalid step: 0, must be positive".into()),
            Some(step) => {
                let lo = lo.max(u.min);
                let start = lo / step * step + (r * step as f64) as i64;
                let list: Vec<String> = (start..=hi)
                    .step_by(step as usize)
                    .filter(|i| *i >= lo)
                    .map(|i| i.to_string())
                    .collect();
                out.push_str(&list.join(","));
            }
        }
    }
    out.push_str(&value[from..]);
    Ok(out)
}

/// `#parseField`, plus what `CronField`'s constructor derives from `raw`.
fn parse_values(raw: &str, u: &Unit) -> Res<Vec<Val>> {
    let value = if u.names {
        resolve_names(raw)?
    } else {
        raw.to_string()
    };
    let plain = !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_digit()
                || "?,*H/-".contains(c)
                || (u.last && c == 'L')
                || (u.name == DOW.name && c == '#')
        });
    let hashed = || regex::Regex::new(r"H\(\d+-\d+\)|H/\d+").is_ok_and(|re| re.is_match(&value));
    if !plain && !hashed() {
        return Err(format!("Invalid characters, got value: {value}"));
    }
    let value = value.replace(['*', '?'], &format!("{}-{}", u.min, u.max));
    let value = resolve_hashed(&value, u)?;
    let mut values = vec![];
    for atom in value.split(',') {
        if atom.is_empty() {
            return Err("Invalid list value format".into());
        }
        parse_repeat(atom, u, &mut values)?;
    }
    Ok(values)
}

fn parse_repeat(atom: &str, u: &Unit, values: &mut Vec<Val>) -> Res<()> {
    let parts: Vec<&str> = atom.split('/').collect();
    match parts[..] {
        [range] => parse_range(range, Some(1), u, values),
        // A lone number before `/` runs to the maximum.
        [range, step] if parse_int(range).is_some() => {
            parse_range(&format!("{range}-{}", u.max), parse_int(step), u, values)
        }
        [range, step] => parse_range(range, parse_int(step), u, values),
        _ => Err(format!("Invalid repeat: {atom}")),
    }
}

fn parse_range(range: &str, step: Option<i64>, u: &Unit, values: &mut Vec<Val>) -> Res<()> {
    let (lo, hi) = (u.min, u.max);
    let mut parts = range.split('-');
    let (first, second) = (parts.next().unwrap_or(""), parts.next());
    let Some(second) = second else {
        if u.last && range.contains('L') {
            values.push(Val::Last(range.to_string()));
            return Ok(());
        }
        let n = parse_int(range).filter(|n| (lo..=hi).contains(n));
        let n = n.filter(|_| range.bytes().all(|b| b.is_ascii_digit()));
        let shown = range
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| parse_int(range))
            .flatten()
            .map_or(range.to_string(), |n| n.to_string());
        let n = n.ok_or(format!(
            "Constraint error, got value {shown} expected range {lo}-{hi}"
        ))?;
        values.push(Val::Num(if u.name == DOW.name { n % 7 } else { n }));
        return Ok(());
    };
    let (a, b) = (parse_int(first), parse_int(second));
    let (Some(min), Some(max)) = (a.filter(|n| *n >= lo), b.filter(|n| *n <= hi)) else {
        return Err(format!(
            "Constraint error, got range {}-{} expected range {lo}-{hi}",
            shown(a),
            shown(b)
        ));
    };
    if min > max {
        return Err(format!(
            "Invalid range: {min}-{max}, min({min}) > max({max})"
        ));
    }
    let step = step.filter(|s| *s > 0).ok_or(format!(
        "Constraint error, cannot repeat at every {} time.",
        shown(step)
    ))?;
    // Sunday written as 7 is also 0.
    let sunday = u.name == DOW.name && max % 7 == 0;
    if sunday {
        values.push(Val::Num(0));
    }
    values.extend(
        (min..=max)
            .step_by(step as usize)
            .filter(|n| !(sunday && *n == 0))
            .map(Val::Num),
    );
    Ok(())
}

/// `CronField`'s constructor and `validate`.
fn field(mut values: Vec<Val>, raw: &str, u: &Unit) -> Res<Field> {
    values.sort_by(|a, b| match (a, b) {
        (Val::Num(a), Val::Num(b)) => a.cmp(b),
        (Val::Num(_), Val::Last(_)) => std::cmp::Ordering::Less,
        (Val::Last(_), Val::Num(_)) => std::cmp::Ordering::Greater,
        (Val::Last(a), Val::Last(b)) => a.cmp(b),
    });
    for v in &values {
        if let Val::Last(s) = v {
            let digits = s.strip_suffix('L').unwrap_or("x");
            if digits.len() > 2 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!(
                    "{} Validation error, got value {s} expected range {}-{} or chars L",
                    u.name, u.min, u.max
                ));
            }
        }
    }
    // A repeated 0 passes: cron-parser tests the duplicate itself for truth,
    // which is why `0,7` is a valid Sunday.
    if let Some(w) = values
        .windows(2)
        .find(|w| w[0] == w[1] && w[0] != Val::Num(0))
    {
        let v = match &w[0] {
            Val::Num(n) => n.to_string(),
            Val::Last(s) => s.clone(),
        };
        return Err(format!(
            "{} Validation error, duplicate values found: {v}",
            u.name
        ));
    }
    Ok(Field {
        last: raw.contains('L') || values.contains(&Val::Last("L".into())),
        wildcard: raw == "*" || raw == "?",
        values,
    })
}

/// `5#2` → (`5`, 2).
fn split_nth(raw: &str) -> Res<(&str, Option<i64>)> {
    let Some((day, _)) = raw.split_once('#') else {
        return Ok((raw, None));
    };
    // The JavaScript class `[,-/]` is a range: comma, dash, dot and slash.
    if let Some(c) = raw.chars().find(|c| (','..='/').contains(c)) {
        return Err(format!(
            "Constraint error, invalid dayOfWeek `#` and `{c}` special characters are incompatible"
        ));
    }
    let mut parts = raw.split('#').skip(1);
    let nth = parts
        .next()
        .and_then(|n| n.parse::<i64>().ok())
        .filter(|n| (1..=5).contains(n) && parts.next().is_none())
        .ok_or("Constraint error, invalid dayOfWeek occurrence number (#)")?;
    Ok((day, Some(nth)))
}

impl Cron {
    /// `CronExpressionParser.parse`; the error is its message.
    pub fn parse(expr: &str) -> Res<Cron> {
        let expr = match PREDEFINED.iter().find(|(name, _)| *name == expr) {
            Some((_, full)) => full,
            None if expr.is_empty() => "0 * * * * *",
            None => expr,
        };
        let trimmed = crate::js::trim(expr);
        let mut atoms: Vec<&str> = trimmed.split(crate::js::is_space).collect();
        if trimmed.is_empty() {
            atoms = vec![""];
        } else {
            atoms.retain(|a| !a.is_empty());
        }
        if atoms.len() > 6 {
            return Err("Invalid cron expression, too many fields".into());
        }
        const DEFAULTS: [&str; 6] = ["*", "*", "*", "*", "*", "0"];
        let mut all = DEFAULTS[atoms.len()..].to_vec();
        all.append(&mut atoms);
        // Parsed in cron-parser's order, so the first mistake is the same one.
        let second = parse_values(all[0], &SECOND)?;
        let minute = parse_values(all[1], &MINUTE)?;
        let hour = parse_values(all[2], &HOUR)?;
        let month = parse_values(all[4], &MONTH)?;
        let dom = parse_values(all[3], &DOM)?;
        let (day, nth) = split_nth(all[5])?;
        let dow = parse_values(day, &DOW)?;
        Ok(Cron {
            second: field(second, all[0], &SECOND)?,
            minute: field(minute, all[1], &MINUTE)?,
            hour: field(hour, all[2], &HOUR)?,
            dom: field(dom, all[3], &DOM)?,
            month: field(month, all[4], &MONTH)?,
            dow: field(dow, all[5], &DOW)?,
            nth,
        })
    }

    /// The fires strictly after `from_ms`, in `zone`.
    pub fn fires<'a>(&'a self, from_ms: i64, zone: &'a Zone) -> Fires<'a> {
        Fires {
            cron: self,
            at: Clock {
                ts: from_ms,
                zone,
                dst_start: None,
                dst_end: None,
            },
        }
    }

    /// `#matchDayOfMonth`.
    fn matches_day(&self, c: &Clock) -> Res<bool> {
        let l = c.local();
        let days = month_days(l.year, l.month);
        let dom = self.dom.has(l.day) || (self.dom.last && l.day == days);
        let mut dow = self.dow.has(i64::from(l.weekday));
        if !dow && self.dow.last {
            for v in &self.dow.values {
                let text = match v {
                    Val::Num(n) => n.to_string(),
                    Val::Last(s) => s.clone(),
                };
                let day = parse_int(&text[..1]).ok_or(format!(
                    "Invalid last weekday of the month expression: {text}"
                ))?;
                dow = i64::from(l.weekday) == day % 7 && l.day > days - 7;
                if dow {
                    break;
                }
            }
        }
        Ok(match (self.dom.wildcard, self.dow.wildcard) {
            (false, false) => dom || dow,
            (_, true) => dom,
            (true, false) => dow,
        })
    }
}

fn month_days(y: i64, m: i64) -> i64 {
    let next = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    days_from_civil(next.0, next.1, 1) - days_from_civil(y, m, 1)
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Minute,
    Hour,
    Second,
}

/// `CronDate`: a Luxon `DateTime` in a zone, with the clock-change marks.
#[derive(Clone)]
struct Clock<'a> {
    ts: i64,
    zone: &'a Zone,
    dst_start: Option<i64>,
    dst_end: Option<i64>,
}

const MIN_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

impl Clock<'_> {
    fn local(&self) -> crate::tz::Local {
        self.zone.local_of(self.ts)
    }
    fn wall(&self) -> i64 {
        self.ts + self.zone.offset_at(self.ts)
    }
    fn hour(&self) -> i64 {
        i64::from(self.local().hour)
    }
    /// Luxon `fixOffset`: the instant a wall-clock time names, preferring the
    /// offset already in effect.
    fn set_wall(&mut self, wall: i64) {
        let o = self.zone.offset_at(self.ts);
        let guess = wall - o;
        let o2 = self.zone.offset_at(guess);
        self.ts = if o == o2 {
            guess
        } else {
            let guess = guess - (o2 - o);
            let o3 = self.zone.offset_at(guess);
            if o2 == o3 {
                guess
            } else {
                wall - o2.min(o3)
            }
        };
    }
    fn floor(&mut self, unit_ms: i64) {
        let w = self.wall();
        self.set_wall(w - w.rem_euclid(unit_ms));
    }
    fn next_day(&mut self) {
        self.set_wall(self.wall() + DAY_MS);
        self.floor(DAY_MS);
    }
    fn next_month(&mut self) {
        let l = self.local();
        let (y, m) = if l.month == 12 {
            (l.year + 1, 1)
        } else {
            (l.year, l.month + 1)
        };
        let day = l.day.min(month_days(y, m));
        let time = self.wall().rem_euclid(DAY_MS);
        self.set_wall(days_from_civil(y, m, day) * DAY_MS + time);
        self.set_wall(days_from_civil(y, m, 1) * DAY_MS);
    }
    fn step(&mut self, by: Step) {
        match by {
            Step::Second => self.ts += 1000,
            Step::Minute => {
                self.ts += MIN_MS;
                self.floor(MIN_MS);
            }
            Step::Hour => {
                self.ts += HOUR_MS;
                self.floor(HOUR_MS);
            }
        }
    }
    /// `applyDateOperation`: step, and mark a clock change stepped over.
    fn apply(&mut self, by: Step, hours: usize) {
        let before = self.hour();
        self.step(by);
        let l = self.local();
        let now = i64::from(l.hour);
        if hours == 24 {
            return;
        }
        if now - before == 2 {
            self.dst_start = Some(now);
        } else if now == before && l.minute == 0 && l.second == 0 {
            self.dst_end = Some(now);
        }
    }
    /// `set({ hour | minute | second })`.
    fn set(&mut self, by: Step, v: i64) {
        let (unit, span) = match by {
            Step::Second => (1000, MIN_MS),
            Step::Minute => (MIN_MS, HOUR_MS),
            Step::Hour => (HOUR_MS, DAY_MS),
        };
        let w = self.wall();
        let old = w.rem_euclid(span) / unit;
        self.set_wall(w + (v - old) * unit);
    }
    fn on_change_day(&self) -> bool {
        let mut a = self.clone();
        a.floor(DAY_MS);
        let mut b = self.clone();
        b.next_day();
        self.zone.offset_at(a.ts) != self.zone.offset_at(b.ts - 1)
    }
}

/// `CronExpression`'s iterator, forward only.
pub struct Fires<'a> {
    cron: &'a Cron,
    at: Clock<'a>,
}

/// cron-parser gives up after this many steps and answers where it stands.
const LOOP_LIMIT: u32 = 10_000;

impl Fires<'_> {
    /// `next()`: the next fire's instant.
    pub fn next_fire(&mut self) -> Res<i64> {
        let cron = self.cron;
        let c = &mut self.at;
        let start = c.ts;
        let hours = cron.hour.values.len();
        for _ in 1..LOOP_LIMIT {
            if !cron.matches_day(c)? || cron.nth.is_some_and(|n| (c.local().day + 6) / 7 != n) {
                c.next_day();
                continue;
            }
            if !cron.month.has(c.local().month) {
                c.next_month();
                continue;
            }
            if !cron.match_hour(c, hours) {
                continue;
            }
            let l = c.local();
            if !cron.minute.has(i64::from(l.minute)) {
                match cron.minute.after(i64::from(l.minute)) {
                    Some(m) => c.set(Step::Minute, m),
                    None => {
                        c.apply(Step::Hour, hours);
                        c.set(Step::Minute, cron.minute.min());
                    }
                }
                c.set(Step::Second, cron.second.min());
                continue;
            }
            if !cron.second.has(i64::from(l.second)) {
                match cron.second.after(i64::from(l.second)) {
                    Some(s) => c.set(Step::Second, s),
                    None => {
                        c.apply(Step::Minute, hours);
                        c.set(Step::Second, cron.second.min());
                    }
                }
                continue;
            }
            if c.ts == start {
                c.apply(Step::Second, hours);
                continue;
            }
            break;
        }
        c.ts -= c.ts.rem_euclid(1000);
        Ok(c.ts)
    }
}

impl Cron {
    /// `#matchHour`: false after moving the clock.
    fn match_hour(&self, c: &mut Clock, hours: usize) -> bool {
        let now = c.hour();
        // The hour before this one was skipped: its fires happen now.
        if c.dst_start == Some(now) {
            if self.hour.has(now - 1) {
                return true;
            }
            c.step(Step::Hour);
            return false;
        }
        // The repeated hour does not fire twice.
        if c.dst_end == Some(now) {
            c.dst_end = None;
            c.apply(Step::Hour, hours);
            return false;
        }
        if self.hour.has(now) {
            return true;
        }
        c.dst_start = None;
        let Some(next) = self.hour.after(now) else {
            c.next_day();
            return false;
        };
        if c.on_change_day() {
            for _ in now..next {
                c.apply(Step::Hour, hours);
            }
        } else {
            c.set(Step::Hour, next);
        }
        c.set(Step::Minute, self.minute.min());
        c.set(Step::Second, self.second.min());
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(expr: &str, from: &str, tz: &str) -> String {
        let zone = Zone::load(tz).unwrap();
        let from = crate::js::parse_iso(from).unwrap() as i64;
        let at = Cron::parse(expr)
            .and_then(|c| c.fires(from, &zone).next_fire())
            .unwrap();
        crate::js::iso(at as f64)
    }

    #[test]
    fn clock_changes_neither_drop_nor_repeat_a_fire() {
        let ams = "Europe/Amsterdam";
        // 02:30 does not exist on March 29: it fires at 03:30, then as usual.
        let spring = next("30 2 * * *", "2026-03-28T22:00:00Z", ams);
        assert_eq!(spring, "2026-03-29T01:30:00.000Z");
        assert_eq!(next("30 2 * * *", &spring, ams), "2026-03-30T00:30:00.000Z");
        // 02:30 happens twice on October 25 and fires once.
        let autumn = next("30 2 * * *", "2026-10-24T22:00:00Z", ams);
        assert_eq!(autumn, "2026-10-25T00:30:00.000Z");
        assert_eq!(next("30 2 * * *", &autumn, ams), "2026-10-26T01:30:00.000Z");
        // Nine in the morning stays nine on the wall.
        assert_eq!(
            next("0 9 * * *", "2026-10-24T12:00:00Z", ams),
            "2026-10-25T08:00:00.000Z"
        );
    }

    #[test]
    fn a_hashed_field_stays_in_its_range() {
        for _ in 0..200 {
            let c = Cron::parse("H(10-20) H/6 * * *").unwrap();
            assert!((10..=20).contains(&c.minute.min()));
            assert_eq!(c.hour.values.len(), 4);
        }
        assert!(Cron::parse("H(20-10) * * * *").is_err());
    }
}
