//! The command tree, argument parser and help/usage text in Rust (R7).
//!
//! Until R7 the Rust engine took only the plain forms of a command and left
//! help, usage errors and parser corner cases to the TypeScript engine. R7
//! owns them for every command, so R9 can delete the TypeScript CLI without
//! losing user-visible help or error text.
//!
//! This module mirrors citty's `renderUsage` and `parseArgs` (the parser the
//! TypeScript CLI uses today) byte-for-byte for the non-TTY output the
//! contract runner records, including its `[log] ` prefix (consola's default
//! reporter) and its parser quirks: unknown flags are accepted, a boolean
//! flag followed by a non-boolean word pushes that word into the positionals,
//! `--no-x` sets false, a repeated flag becomes a list and `String(list)`
//! joins with commas. The colour codes are applied only on a colour-capable
//! terminal, like consola.
//!
//! Commands are declared as data ([`CommandDef`]); a leaf's `run` receives
//! the parsed arguments. Commands that are not ported yet still return `None`
//! from `run_native` and never reach this module.

use crate::js;
use std::io::IsTerminal;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArgKind {
    Positional,
    String,
    Boolean,
}

pub struct ArgDef {
    pub name: &'static str,
    pub kind: ArgKind,
    /// Positionals: required unless false. Flags: only required when true.
    pub required: bool,
    pub description: &'static str,
    /// citty's `default`: `None` when the argument has no default. Some(_)
    /// means it is never required, and the usage line shows it — a boolean
    /// defaulting to true renders as `--no-<name>`, a string as `--<name>="v"`.
    /// The value is the JS default's text (`true` or the string itself).
    pub default: Option<&'static str>,
    /// citty's `alias`: a single extra flag name that parses as this one.
    /// Help renders it with a single dash (`-dry-run, --dryrun`); the parser
    /// accepts `--<alias>` and copies the result onto the canonical name.
    pub alias: Option<&'static str>,
}

pub struct CommandDef {
    pub name: &'static str,
    pub description: &'static str,
    pub args: &'static [ArgDef],
    pub subcommands: &'static [CommandDef],
    pub run: Option<fn(&Parsed) -> i32>,
}

/// The command that contains the one being rendered (citty's `parent`):
/// only the root carries a version, and a subcommand's parent does not pass
/// the root's version down (citty: `cmdMeta.version || parentMeta.version`).
#[derive(Clone, Copy)]
pub struct Parent {
    pub name: &'static str,
    pub version: Option<&'static str>,
}

/// One option's value when the caller needs the exact string it was given:
/// absent, a single string, or some other parsed shape.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RawStr<'a> {
    Absent,
    Str(&'a str),
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Str(String),
    Num(f64),
    List(Vec<Value>),
}

impl Value {
    fn truthy(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Str(s) => !s.is_empty(),
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            // An array is truthy in JavaScript, even when empty.
            Value::List(_) => true,
        }
    }

    fn js_string(&self) -> String {
        match self {
            Value::Bool(b) => b.to_string(),
            Value::Str(s) => s.clone(),
            Value::Num(n) => js_number_string(*n),
            Value::List(items) => items
                .iter()
                .map(Value::js_string)
                .collect::<Vec<_>>()
                .join(","),
        }
    }
}

/// citty's `splitByCase`: split on `-`, `_`, `/`, `.` and on camelCase
/// word boundaries, keeping acronym runs together, like the original.
fn split_by_case(input: &str) -> Vec<String> {
    const SPLITTERS: [char; 4] = ['-', '_', '/', '.'];
    let mut parts: Vec<String> = Vec::new();
    let mut buff = String::new();
    let mut previous_upper: Option<bool> = None;
    let mut previous_splitter = false;
    for ch in input.chars() {
        let is_splitter = SPLITTERS.contains(&ch);
        if is_splitter {
            parts.push(std::mem::take(&mut buff));
            previous_upper = None;
            previous_splitter = true;
            continue;
        }
        // citty's isUppercase: digits are "undefined" (neither upper nor lower).
        let is_upper: Option<bool> = if ch.is_ascii_digit() {
            None
        } else {
            Some(ch != ch.to_lowercase().next().unwrap_or(ch))
        };
        if !previous_splitter {
            if previous_upper == Some(false) && is_upper == Some(true) {
                parts.push(std::mem::take(&mut buff));
                buff.push(ch);
                previous_upper = is_upper;
                previous_splitter = false;
                continue;
            }
            if previous_upper == Some(true) && is_upper == Some(false) && buff.chars().count() > 1 {
                let mut chars: Vec<char> = buff.chars().collect();
                let last = chars.pop().unwrap();
                parts.push(chars.into_iter().collect());
                buff = String::new();
                buff.push(last);
                buff.push(ch);
                previous_upper = is_upper;
                previous_splitter = false;
                continue;
            }
        }
        buff.push(ch);
        previous_upper = is_upper;
        previous_splitter = false;
    }
    parts.push(buff);
    parts
}

/// citty's `camelCase` (`lowerFirst(pascalCase(str))`).
fn camel_case(input: &str) -> String {
    let joined: String = split_by_case(input)
        .iter()
        .map(|p| {
            let mut c = p.chars();
            match c.next() {
                Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect();
    let mut c = joined.chars();
    match c.next() {
        Some(first) => first.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// citty's `kebabCase`.
fn kebab_case(input: &str) -> String {
    split_by_case(input)
        .iter()
        .map(|p| p.to_lowercase())
        .collect::<Vec<_>>()
        .join("-")
}

/// The values parsed for a leaf command, addressed by argument name.
#[derive(Debug)]
pub struct Parsed {
    values: Vec<(String, Value)>,
    /// The argv the parse consumed, in order (citty's `rawArgs`): `ask` needs
    /// it to see a bare `-` that parsing swallowed as an option.
    raw: Vec<String>,
}

impl Parsed {
    /// citty reads `args[prop] ?? args[camelCase(prop)] ?? args[kebabCase(prop)]`,
    /// so a definition written `allowEmpty` also finds the `--allow-empty` key.
    fn raw(&self, name: &str) -> Option<&Value> {
        let exact = self.values.iter().find(|(k, _)| k == name);
        if let Some((_, v)) = exact {
            return Some(v);
        }
        for alt in [camel_case(name), kebab_case(name)] {
            if let Some((_, v)) = self.values.iter().find(|(k, _)| *k == alt) {
                return Some(v);
            }
        }
        None
    }

    /// JavaScript truthiness of the value (`args.x ? ...`).
    pub fn truthy(&self, name: &str) -> bool {
        self.raw(name).map(Value::truthy).unwrap_or(false)
    }

    /// The argv this parse consumed (citty's `rawArgs`).
    pub fn raw_args(&self) -> &[String] {
        &self.raw
    }

    /// JavaScript `args.x === true`: a repeated flag parses as a list, which
    /// is truthy but not `=== true`.
    pub fn is_true(&self, name: &str) -> bool {
        matches!(self.raw(name), Some(Value::Bool(true)))
    }

    /// JavaScript `String(args.x)`; `None` when the argument is undefined.
    pub fn text(&self, name: &str) -> Option<String> {
        self.raw(name).map(Value::js_string)
    }

    /// `Array.isArray(args.x) ? args.x.map(String) : [String(args.x)]`; empty
    /// when the argument is undefined.
    pub fn texts(&self, name: &str) -> Vec<String> {
        match self.raw(name) {
            None => vec![],
            Some(Value::List(list)) => list.iter().map(Value::js_string).collect(),
            Some(v) => vec![v.js_string()],
        }
    }

    /// `args.x ? String(args.x) : undefined`.
    pub fn truthy_text(&self, name: &str) -> Option<String> {
        if self.truthy(name) {
            self.text(name)
        } else {
            None
        }
    }

    /// True when the flag was given as `--no-x` (mri's `x = false`).
    pub fn is_false_flag(&self, name: &str) -> bool {
        matches!(self.raw(name), Some(Value::Bool(false)))
    }

    /// The raw value when it is a single string (a string-typed option keeps
    /// its exact text); [`RawStr::Absent`] when not given; [`RawStr::Other`]
    /// for any other shape (bool, number, list), which the caller may hand
    /// back to the engine.
    pub fn str_value(&self, name: &str) -> RawStr<'_> {
        match self.raw(name) {
            None => RawStr::Absent,
            Some(Value::Str(s)) => RawStr::Str(s),
            Some(_) => RawStr::Other,
        }
    }
}

fn put(values: &mut Vec<(String, Value)>, name: &str, value: Value) {
    if let Some((_, old)) = values.iter_mut().find(|(k, _)| k == name) {
        match old {
            Value::List(list) => list.push(value),
            _ => {
                let prev = old.clone();
                *old = Value::List(vec![prev, value]);
            }
        }
    } else {
        values.push((name.to_string(), value));
    }
}

/// mri's `out[key] = false` for `--no-x`: a direct assignment, replacing any
/// earlier value (and any earlier list of values), not a merge.
fn set(values: &mut Vec<(String, Value)>, name: &str, value: Value) {
    if let Some((_, old)) = values.iter_mut().find(|(k, _)| k == name) {
        *old = value;
    } else {
        values.push((name.to_string(), value));
    }
}

/// JavaScript `String(+s)` for the numeric case; `None` when `+s` is not a
/// finite number (so mri keeps the original string).
fn js_finite_number(s: &str) -> Option<f64> {
    let t = js::trim(s);
    if t.is_empty() {
        return Some(0.0);
    }
    let lower = t.to_ascii_lowercase();
    if lower.contains("inf") || lower.contains("nan") || lower.contains('_') {
        return None;
    }
    let n = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()? as f64
    } else if let Some(o) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        u64::from_str_radix(o, 8).ok()? as f64
    } else if let Some(b) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        u64::from_str_radix(b, 2).ok()? as f64
    } else {
        t.parse::<f64>().ok()?
    };
    if n.is_finite() {
        Some(n)
    } else {
        None
    }
}

/// JavaScript `String(number)`: the ECMAScript Number::toString form, with
/// its exponent boundaries (plain from 1e-6 up to just below 1e21,
/// otherwise `d[.ddd]e[+-]d`). The shortest round-trip digits come from
/// Rust's LowerExp formatting; only the notation is JS's.
pub(crate) fn js_number_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n.is_infinite() {
        return if n > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    if n == 0.0 {
        return "0".into();
    }
    let neg = n < 0.0;
    let repr = format!("{:e}", n.abs());
    let (mantissa, exp) = repr
        .split_once('e')
        .expect("LowerExp always has an exponent");
    let exp: i32 = exp.parse().expect("LowerExp exponent is an integer");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let point = exp + 1;
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if k <= point && point <= 21 {
        out.push_str(&digits);
        for _ in 0..(point - k) {
            out.push('0');
        }
    } else if 0 < point && point <= 21 {
        out.push_str(&digits[..point as usize]);
        out.push('.');
        out.push_str(&digits[point as usize..]);
    } else if -6 < point && point <= 0 {
        out.push_str("0.");
        for _ in 0..(-point) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let e = point - 1;
        if e >= 0 {
            out.push('+');
        }
        out.push_str(&e.to_string());
    }
    out
}

enum Raw {
    Bool(bool),
    Str(String),
}

fn to_val(
    values: &mut Vec<(String, Value)>,
    positionals: &mut Vec<Value>,
    name: &str,
    val: Raw,
    strings: &[&str],
    booleans: &[&str],
) {
    // mri's toVal: string option, then a boolean value, then a boolean
    // option (a non-true/false word becomes a positional), then untyped.
    let nxt = if strings.contains(&name) {
        match val {
            Raw::Bool(true) => Value::Str(String::new()),
            Raw::Bool(false) => Value::Str("false".into()),
            Raw::Str(s) => Value::Str(s),
        }
    } else if booleans.contains(&name) {
        match val {
            Raw::Bool(b) => Value::Bool(b),
            Raw::Str(s) if s == "false" => Value::Bool(false),
            Raw::Str(s) if s == "true" => Value::Bool(true),
            Raw::Str(s) => {
                let truthy = !s.is_empty();
                let coerced = match js_finite_number(&s) {
                    Some(n) => Value::Num(n),
                    None => Value::Str(s),
                };
                positionals.push(coerced);
                Value::Bool(truthy)
            }
        }
    } else {
        match val {
            Raw::Bool(b) => Value::Bool(b),
            Raw::Str(s) => match js_finite_number(&s) {
                Some(n) => Value::Num(n),
                None => Value::Str(s),
            },
        }
    };
    put(values, name, nxt);
}

/// citty's `parseArgs` over mri's `parseRawArgs` for these definitions.
pub fn parse_args(raw: &[String], defs: &[ArgDef]) -> Result<Parsed, String> {
    // mri's alias table: each canonical name points at its aliases, and each
    // alias points back at the canonical name, so both spellings share the
    // string/boolean coercion lists below.
    let mut alias_map: Vec<(String, Vec<String>)> = Vec::new();
    for d in defs {
        if let Some(a) = d.alias {
            let name = d.name.to_string();
            let alias = a.to_string();
            alias_map.push((name.clone(), vec![alias.clone()]));
            alias_map.push((alias, vec![name]));
        }
    }
    let alias_targets = |name: &str| -> Vec<String> {
        alias_map
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let mut strings: Vec<&str> = defs
        .iter()
        .filter(|d| d.kind == ArgKind::String)
        .map(|d| d.name)
        .collect();
    let mut booleans: Vec<&str> = defs
        .iter()
        .filter(|d| d.kind == ArgKind::Boolean)
        .map(|d| d.name)
        .collect();
    for (name, _) in &alias_map {
        let canonical_kind = defs
            .iter()
            .find(|d| d.name == name.as_str())
            .map(|d| d.kind);
        let kind = canonical_kind.or_else(|| {
            defs.iter()
                .find(|d| d.alias == Some(name.as_str()))
                .map(|d| d.kind)
        });
        match kind {
            Some(ArgKind::String) if !strings.contains(&name.as_str()) => {
                strings.push(name.as_str())
            }
            Some(ArgKind::Boolean) if !booleans.contains(&name.as_str()) => {
                booleans.push(name.as_str())
            }
            _ => {}
        }
    }

    let mut values: Vec<(String, Value)> = Vec::new();
    let mut positionals: Vec<Value> = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        let arg = raw[i].as_str();
        if arg == "--" {
            i += 1;
            while i < raw.len() {
                positionals.push(Value::Str(raw[i].clone()));
                i += 1;
            }
            break;
        }
        let dashes = arg.bytes().take_while(|b| *b == b'-').count();
        if dashes == 0 {
            positionals.push(Value::Str(arg.to_string()));
        } else if arg[dashes..].starts_with("no-") {
            let name = &arg[dashes + 3..];
            // mri: `out[name] = false`, a direct assignment.
            set(&mut values, name, Value::Bool(false));
        } else {
            let bytes = arg.as_bytes();
            let mut idx = dashes + 1;
            while idx < arg.len() && bytes[idx] != b'=' {
                idx += 1;
            }
            let name = &arg[dashes..idx.min(arg.len())];
            let inline = if idx < arg.len() { &arg[idx + 1..] } else { "" };
            let val = if !inline.is_empty() {
                Raw::Str(inline.to_string())
            } else if i + 2 > raw.len() || raw[i + 1].starts_with('-') {
                Raw::Bool(true)
            } else {
                i += 1;
                Raw::Str(raw[i].clone())
            };
            if dashes == 2 {
                to_val(
                    &mut values,
                    &mut positionals,
                    name,
                    val,
                    &strings,
                    &booleans,
                );
            } else {
                let chars: Vec<char> = name.chars().collect();
                for (ci, ch) in chars.iter().enumerate() {
                    // mri: `idx + 1 < arr.length || val` — every character but
                    // the last of a short-flag group gets the literal `true`.
                    let v = if ci + 1 < chars.len() {
                        Raw::Bool(true)
                    } else {
                        match &val {
                            Raw::Bool(b) => Raw::Bool(*b),
                            Raw::Str(s) => Raw::Str(s.clone()),
                        }
                    };
                    to_val(
                        &mut values,
                        &mut positionals,
                        &ch.to_string(),
                        v,
                        &strings,
                        &booleans,
                    );
                }
            }
        }
        i += 1;
    }
    // mri's alias pass: `out[alias] = out[name]`, in the order the keys were
    // first seen. Each alias target gets a direct assignment, so a flag given
    // under both spellings ends up with the later key's value. It runs before
    // citty's required-argument check, so a required flag supplied under its
    // alias is seen as present.
    let keys: Vec<String> = values.iter().map(|(k, _)| k.clone()).collect();
    for k in keys {
        let targets = alias_targets(&k);
        if targets.is_empty() {
            continue;
        }
        let value = match values.iter().find(|(key, _)| *key == k) {
            Some((_, v)) => v.clone(),
            None => continue,
        };
        for t in targets {
            set(&mut values, &t, value.clone());
        }
    }

    let mut take = 0usize;
    for d in defs {
        if d.kind == ArgKind::Positional {
            let next = positionals.get(take).cloned();
            match next {
                Some(v) => {
                    // citty: `parsedArgsProxy[arg.name] = nextPositionalArgument`
                    // — a direct assignment that replaces any same-named option.
                    set(&mut values, d.name, v);
                    take += 1;
                }
                None if d.default.is_none() && d.required => {
                    return Err(format!(
                        "Missing required positional argument: {}",
                        d.name.to_uppercase()
                    ));
                }
                None => match d.default {
                    // citty assigns the default (undefined included), clearing
                    // any same-named option.
                    Some(def) => set(&mut values, d.name, Value::Str(def.to_string())),
                    None => values.retain(|(k, _)| k != d.name),
                },
            }
        } else if d.required {
            let found = values
                .iter()
                .any(|(k, _)| k == d.name || *k == camel_case(d.name) || *k == kebab_case(d.name));
            if !found {
                return Err(format!("Missing required argument: --{}", d.name));
            }
        }
    }
    // mri's `defaults` pass: an absent flag takes its default (a boolean
    // default arrives as the boolean true, a string as itself).
    for d in defs {
        if d.kind == ArgKind::Positional {
            continue;
        }
        if let Some(default) = d.default {
            if !values.iter().any(|(k, _)| k == d.name) {
                let value = if d.kind == ArgKind::Boolean {
                    Value::Bool(default == "true")
                } else {
                    Value::Str(default.to_string())
                };
                put(&mut values, d.name, value);
            }
        }
    }
    Ok(Parsed {
        values,
        raw: raw.to_vec(),
    })
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn pad_start(s: &str, width: usize) -> String {
    let len = utf16_len(s);
    format!("{}{s}", " ".repeat(width.saturating_sub(len)))
}

fn pad_end(s: &str, width: usize) -> String {
    let len = utf16_len(s);
    format!("{s}{}", " ".repeat(width.saturating_sub(len)))
}

/// citty's `formatLineColumns`: every column — including the first — gets the
/// line prefix, so a trailing empty column still emits its prefix.
fn format_line_columns(lines: &[Vec<String>], prefix: &str) -> String {
    let mut widths: Vec<usize> = Vec::new();
    for line in lines {
        for (i, cell) in line.iter().enumerate() {
            let len = utf16_len(cell);
            if widths.len() <= i {
                widths.push(len);
            } else if len > widths[i] {
                widths[i] = len;
            }
        }
    }
    lines
        .iter()
        .map(|line| {
            line.iter()
                .enumerate()
                .map(|(i, cell)| {
                    let padded = if i == 0 {
                        pad_start(cell, widths[i])
                    } else {
                        pad_end(cell, widths[i])
                    };
                    format!("{prefix}{padded}")
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn heading(text: &str, color: bool) -> String {
    if color {
        format!("\x1b[4m\x1b[1m{text}\x1b[22m\x1b[24m")
    } else {
        text.to_string()
    }
}

/// citty's `renderUsage`. `color` is false for the contract runner and any
/// pipe; consola colours only a terminal that advertises colour.
pub fn render_usage(cmd: &CommandDef, parent: Option<Parent>, color: bool) -> String {
    let command_name = match parent {
        Some(p) => format!("{} {}", p.name, cmd.name),
        None => cmd.name.to_string(),
    };
    let version = parent.and_then(|p| p.version);

    let mut arg_lines: Vec<Vec<String>> = Vec::new();
    let mut pos_lines: Vec<Vec<String>> = Vec::new();
    let mut command_lines: Vec<Vec<String>> = Vec::new();
    let mut usage_line: Vec<String> = Vec::new();

    for arg in cmd.args {
        match arg.kind {
            ArgKind::Positional => {
                let name = arg.name.to_uppercase();
                let required = arg.required && arg.default.is_none();
                let default_hint = arg.default.map(|d| format!("=\"{d}\"")).unwrap_or_default();
                pos_lines.push(vec![
                    format!("`{name}{default_hint}`"),
                    arg.description.to_string(),
                    String::new(),
                ]);
                usage_line.push(if required {
                    format!("<{name}>")
                } else {
                    format!("[{name}]")
                });
            }
            _ => {
                let required = arg.required && arg.default.is_none();
                let arg_str = if arg.kind == ArgKind::Boolean && arg.default == Some("true") {
                    // citty renders a boolean that defaults to true as `--no-x`.
                    let mut parts: Vec<String> =
                        arg.alias.iter().map(|a| format!("--no-{a}")).collect();
                    parts.push(format!("--no-{}", arg.name));
                    parts.join(", ")
                } else {
                    let mut parts: Vec<String> =
                        arg.alias.iter().map(|a| format!("-{a}")).collect();
                    parts.push(format!("--{}", arg.name));
                    let mut s = parts.join(", ");
                    if arg.kind == ArgKind::String {
                        match arg.default {
                            Some(d) if !d.is_empty() => s.push_str(&format!("=\"{d}\"")),
                            _ => {}
                        }
                    }
                    s
                };
                arg_lines.push(vec![
                    format!("`{}{}`", arg_str, if required { " (required)" } else { "" }),
                    arg.description.to_string(),
                ]);
                if required {
                    usage_line.push(arg_str);
                }
            }
        }
    }

    if !cmd.subcommands.is_empty() {
        let mut names: Vec<&str> = Vec::new();
        for sub in cmd.subcommands {
            command_lines.push(vec![format!("`{}`", sub.name), sub.description.to_string()]);
            names.push(sub.name);
        }
        usage_line.push(names.join("|"));
    }

    let mut lines: Vec<String> = Vec::new();
    let header = format!(
        "{} ({}{})",
        cmd.description,
        command_name,
        version.map(|v| format!(" v{v}")).unwrap_or_default()
    );
    lines.push(if color {
        format!("\x1b[90m{header}\x1b[39m")
    } else {
        header
    });
    lines.push(String::new());

    let has_options = !arg_lines.is_empty() || !pos_lines.is_empty();
    lines.push(format!(
        "{} `{}{} {}`",
        heading("USAGE", color),
        command_name,
        if has_options { " [OPTIONS]" } else { "" },
        usage_line.join(" ")
    ));
    lines.push(String::new());

    if !pos_lines.is_empty() {
        lines.push(heading("ARGUMENTS", color));
        lines.push(String::new());
        lines.push(format_line_columns(&pos_lines, "  "));
        lines.push(String::new());
    }
    if !arg_lines.is_empty() {
        lines.push(heading("OPTIONS", color));
        lines.push(String::new());
        lines.push(format_line_columns(&arg_lines, "  "));
        lines.push(String::new());
    }
    if !command_lines.is_empty() {
        lines.push(heading("COMMANDS", color));
        lines.push(String::new());
        lines.push(format_line_columns(&command_lines, "  "));
        lines.push(String::new());
        lines.push(format!(
            "Use `{command_name} <command> --help` for more information about a command."
        ));
    }
    lines.join("\n")
}

/// consola's `n(e)`: an env var is truthy when set to anything non-empty
/// other than "false".
fn env_truthy(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => !v.is_empty() && v != "false",
        Err(_) => false,
    }
}

fn env_present_nonempty(name: &str) -> bool {
    std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false)
}

/// CI providers from consola's detection table (env var, and whether the
/// provider itself makes the run "CI" — some local emulators do not).
const CI_PROVIDERS: &[(&str, bool)] = &[
    ("APPVEYOR", true),
    ("AWS_APP_ID", true),
    ("SYSTEM_TEAMFOUNDATIONCOLLECTIONURI", true),
    ("INPUT_AZURE_STATIC_WEB_APPS_API_TOKEN", true),
    ("AC_APPCIRCLE", true),
    ("bamboo_planKey", true),
    ("BITBUCKET_COMMIT", true),
    ("BITRISE_IO", true),
    ("BUDDY_WORKSPACE_ID", true),
    ("BUILDKITE", true),
    ("CIRCLECI", true),
    ("CIRRUS_CI", true),
    ("CF_PAGES", true),
    ("CODEBUILD_BUILD_ARN", true),
    ("CF_BUILD_ID", true),
    ("DRONE", true),
    ("DRONE_BUILD_EVENT", true),
    ("DSARI", true),
    ("GITHUB_ACTIONS", true),
    ("GITLAB_CI", true),
    ("CI_MERGE_REQUEST_ID", true),
    ("GO_PIPELINE_LABEL", true),
    ("LAYERCI", true),
    ("HUDSON_URL", true),
    ("JENKINS_URL", true),
    ("MAGNUM", true),
    ("NETLIFY", true),
    ("NETLIFY_LOCAL", false),
    ("NEVERCODE", true),
    ("RENDER", true),
    ("SAILCI", true),
    ("SEMAPHORE", true),
    ("SCREWDRIVER", true),
    ("SHIPPABLE", true),
    ("TDDIUM", true),
    ("STRIDER", true),
    ("TEAMCITY_VERSION", true),
    ("TRAVIS", true),
    ("NOW_BUILDER", true),
    ("VERCEL", false),
    ("VERCEL_ENV", false),
    ("APPCENTER_BUILD_ID", true),
    ("CODESANDBOX_SSE", false),
    ("CODESANDBOX_HOST", false),
    ("STACKBLITZ", true),
    ("STORMKIT", true),
    ("CLEAVR", true),
    ("ZEABUR", true),
    ("CODESPHERE_APP_ID", true),
    ("RAILWAY_PROJECT_ID", true),
    ("RAILWAY_SERVICE_ID", true),
    ("DENO_DEPLOYMENT_ID", true),
    ("FIREBASE_APP_HOSTING", true),
];

/// consola's `T || R`: CI (or a CI provider) or a test run. In CI/test the
/// default reporter is the plain `[log] ` / `[error] ` BasicReporter; every
/// other run uses the FancyReporter (which strips `` `tokens` `` unless
/// colour is on, and badges `error`).
///
/// The log-level suppression consola applies under NODE_ENV=test (and the
/// TypeScript source's test-only lock-off) is not mirrored: a built binary
/// never runs in that mode, so no contract case can observe it.
/// The provider probe is consola's `b()`: the first entry whose environment
/// variable is TRUTHY (`process.env[s]`, so an empty value does not match).
fn provider_ci() -> bool {
    for (var, is_ci) in CI_PROVIDERS {
        // consola's provider probe is a plain JS truthiness test on the string
        // (`if (process.env[s])`), so "false" still names a provider.
        if env_present_nonempty(var) {
            return *is_ci;
        }
    }
    false
}

fn basic_reporter() -> bool {
    let t = env_truthy("CI") || provider_ci();
    let r = std::env::var("NODE_ENV")
        .map(|v| v == "test")
        .unwrap_or(false)
        || env_truthy("TEST");
    t || r
}

/// consola/utils `colors` — the module citty renders usage with and the
/// FancyReporter colourises through (dist/shared/consola.DXBYu-KD). It is a
/// different probe from consola's own `isColorSupported`: key presence (not
/// truthiness) for NO_COLOR/FORCE_COLOR, a TTY requires a non-empty TERM, and
/// colour-on-CI needs BOTH `CI` and one of the three classic provider vars.
fn color_supported() -> bool {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    color_decision(
        |name| std::env::var_os(name).is_some(),
        std::env::var("TERM").ok().as_deref(),
        cfg!(windows),
        std::io::stdout().is_terminal(),
        &argv,
    )
}

/// The consola/utils `colors` decision, with the environment, platform and
/// TTY state passed in so the probe itself is unit-testable (the contract
/// runner normalises ANSI away, so the bytes it cannot see are pinned here).
fn color_decision(
    present: impl Fn(&str) -> bool,
    term: Option<&str>,
    windows: bool,
    stdout_is_tty: bool,
    argv: &[String],
) -> bool {
    let disabled = present("NO_COLOR") || argv.iter().any(|a| a == "--no-color");
    let forced = present("FORCE_COLOR") || argv.iter().any(|a| a == "--color");
    let dumb = term == Some("dumb");
    let term_set = term.is_some_and(|t| !t.is_empty());
    let compatible = stdout_is_tty && term_set && !dumb;
    let ci =
        present("CI") && (present("GITHUB_ACTIONS") || present("GITLAB_CI") || present("CIRCLECI"));
    !disabled && (forced || (windows && !dumb) || compatible || ci)
}

fn cyan(text: &str, color: bool) -> String {
    if color {
        format!("\x1b[36m{text}\x1b[39m")
    } else {
        text.to_string()
    }
}

fn underline(text: &str, color: bool) -> String {
    if color {
        format!("\x1b[4m{text}\x1b[24m")
    } else {
        text.to_string()
    }
}

/// consola FancyReporter's `characterFormat`: `` `x` `` is cyan, and
/// `_x_` surrounded by whitespace is underlined. Without colour the tokens
/// just lose their backticks/underscores, which is exactly what the contract
/// runner records.
fn character_format(text: &str, color: bool) -> String {
    let ticks = regex::Regex::new("`([^`]+)`").unwrap();
    let out = ticks
        .replace_all(text, |caps: &regex::Captures| cyan(&caps[1], color))
        .into_owned();
    let underscores = regex::Regex::new(r"\s+_([^_]+)_\s+").unwrap();
    underscores
        .replace_all(&out, |caps: &regex::Captures| {
            format!(" {} ", underline(&caps[1], color))
        })
        .into_owned()
}

/// citty's `showUsage`: consola.log(renderUsage + "\n").
pub fn show_usage(cmd: &CommandDef, parent: Option<Parent>) {
    let color = color_supported();
    let text = render_usage(cmd, parent, color);
    let message = format!("{text}\n");
    let line = if basic_reporter() {
        format!("[log] {message}\n")
    } else {
        format!("{}\n", character_format(&message, color))
    };
    crate::vault::out(&line);
}

/// citty's `consola.error(error.message)` for a CLIError.
pub fn show_error(message: &str) {
    if basic_reporter() {
        crate::vault::err(&format!("[error] {message}\n"));
        return;
    }
    let color = color_supported();
    let msg = character_format(message, color);
    let badge = if color {
        "\x1b[41m\x1b[30m ERROR \x1b[39m\x1b[49m"
    } else {
        " ERROR "
    };
    // FancyReporter badges errors (level < 2): "\n" + line + "\n", then the
    // reporter writes the line plus its own newline to stderr.
    crate::vault::err(&format!("\n{badge} {msg}\n\n"));
}

/// citty's `runMain` catch for a thrown non-CLIError (a command's own
/// `throw new Error(...)`): `consola.error(error, "\n")` prints the error
/// object — the message plus its stack, which names source files and is not
/// part of any contract — and then `consola.error(error.message)` prints the
/// message again. The caller's contract normalisation strips the stack
/// frames, so the badge line twice is what remains.
pub fn show_thrown(message: &str) {
    if basic_reporter() {
        crate::vault::err(&format!("[error] {message}\n\n[error] {message}\n"));
        return;
    }
    let color = color_supported();
    let msg = character_format(message, color);
    let badge = if color {
        "\x1b[41m\x1b[30m ERROR \x1b[39m\x1b[49m"
    } else {
        " ERROR "
    };
    crate::vault::err(&format!("\n{badge} {msg}\n\n{badge} {msg}\n\n"));
}

fn help_target(
    cmd: &'static CommandDef,
    argv: &[String],
    parent: Option<Parent>,
) -> (&'static CommandDef, Option<Parent>) {
    let mut cur = cmd;
    let mut par = parent;
    let mut rest = argv;
    while let Some(i) = rest.iter().position(|a| !a.starts_with('-')) {
        let Some(sub) = cur.subcommands.iter().find(|c| c.name == rest[i]) else {
            break;
        };
        rest = &rest[i + 1..];
        par = Some(Parent {
            name: cur.name,
            version: None,
        });
        cur = sub;
    }
    (cur, par)
}

fn run_cmd(cmd: &'static CommandDef, argv: &[String], parent: Option<Parent>) -> i32 {
    let parsed = match parse_args(argv, cmd.args) {
        Ok(p) => p,
        Err(msg) => {
            show_usage(cmd, parent);
            show_error(&msg);
            return 1;
        }
    };
    if !cmd.subcommands.is_empty() {
        if let Some(i) = argv.iter().position(|a| !a.starts_with('-')) {
            let name = argv[i].as_str();
            if let Some(sub) = cmd.subcommands.iter().find(|c| c.name == name) {
                return run_cmd(
                    sub,
                    &argv[i + 1..],
                    Some(Parent {
                        name: cmd.name,
                        version: None,
                    }),
                );
            }
            show_usage(cmd, parent);
            show_error(&format!("Unknown command `{name}`"));
            return 1;
        }
    }
    match cmd.run {
        Some(run) => run(&parsed),
        None => {
            show_usage(cmd, parent);
            show_error("No command specified.");
            1
        }
    }
}

/// citty's `runMain` for a command tree whose parent is already known
/// (`--help`/`-h` anywhere prints usage for the deepest named subcommand;
/// parse and dispatch errors print usage plus `[error] …` and exit 1).
pub fn run_command(cmd: &'static CommandDef, argv: &[String], parent: Option<Parent>) -> i32 {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        let (target, par) = help_target(cmd, argv, parent);
        show_usage(target, par);
        return 0;
    }
    run_cmd(cmd, argv, parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_ARGS: &[ArgDef] = &[
        ArgDef {
            name: "path",
            kind: ArgKind::Positional,
            default: None,
            alias: None,
            required: false,
            description: "Path",
        },
        ArgDef {
            name: "force",
            kind: ArgKind::Boolean,
            default: None,
            alias: None,
            required: false,
            description: "Force",
        },
        ArgDef {
            name: "purpose",
            kind: ArgKind::String,
            default: None,
            alias: None,
            required: false,
            description: "Purpose",
        },
        ArgDef {
            name: "a",
            kind: ArgKind::Boolean,
            default: None,
            alias: None,
            required: false,
            description: "Short boolean",
        },
    ];

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// citty's positional assignment is a direct assignment
    /// (`parsedArgsProxy[arg.name] = ...`): it replaces an earlier option of
    /// the same name, and a missing optional positional clears one.
    #[test]
    fn a_positional_overwrites_a_same_named_option() {
        const ARGS: &[ArgDef] = &[
            ArgDef {
                name: "name",
                kind: ArgKind::Positional,
                required: false,
                description: "Name",
                default: None,
                alias: None,
            },
            ArgDef {
                name: "value",
                kind: ArgKind::Positional,
                required: false,
                description: "Value",
                default: None,
                alias: None,
            },
        ];
        // citty@0.1.6: parseArgs(["--name", "x", "NAME"]) -> name = "NAME";
        // the option value does not join it into a list.
        let p = parse_args(&a(&["--name", "x", "NAME"]), ARGS).unwrap();
        assert_eq!(p.text("name").as_deref(), Some("NAME"));
        // parseArgs(["NAME", "--value", "VAL"]): the absent positional clears
        // the same-named option, so value is undefined (vault reads stdin).
        let p = parse_args(&a(&["NAME", "--value", "VAL"]), ARGS).unwrap();
        assert_eq!(p.text("name").as_deref(), Some("NAME"));
        assert_eq!(p.str_value("value"), RawStr::Absent);
        // Both positionals fill in order; a later option does not overwrite.
        let p = parse_args(&a(&["NAME", "VAL"]), ARGS).unwrap();
        assert_eq!(p.text("name").as_deref(), Some("NAME"));
        assert_eq!(p.str_value("value"), RawStr::Str("VAL"));
    }

    /// A positional default is assigned when no value is left (citty's
    /// `parsedArgsProxy[arg.name] = arg.default`).
    #[test]
    fn a_missing_positional_takes_its_default() {
        const ARGS: &[ArgDef] = &[ArgDef {
            name: "mode",
            kind: ArgKind::Positional,
            required: false,
            description: "Mode",
            default: Some("fast"),
            alias: None,
        }];
        let p = parse_args(&a(&[]), ARGS).unwrap();
        assert_eq!(p.text("mode").as_deref(), Some("fast"));
        let p = parse_args(&a(&["slow"]), ARGS).unwrap();
        assert_eq!(p.text("mode").as_deref(), Some("slow"));
        // A same-named option is replaced by the default as well.
        let p = parse_args(&a(&["--mode", "other"]), ARGS).unwrap();
        assert_eq!(p.text("mode").as_deref(), Some("fast"));
    }

    /// `--no-x` is a direct assignment (`out[key] = false`), so it replaces
    /// an earlier value instead of pairing with it in a list.
    #[test]
    fn no_flag_overwrites_the_earlier_value() {
        // Boolean: --force --no-force reads false (JS `args.force` false).
        let p = parse_args(&a(&["/w", "--force", "--no-force"]), TEST_ARGS).unwrap();
        assert_eq!(p.text("path").as_deref(), Some("/w"));
        assert!(!p.truthy("force"));
        assert_eq!(p.text("force").as_deref(), Some("false"));
        // ... and the reverse order pairs the two: [false, true], truthy.
        let p = parse_args(&a(&["/w", "--no-force", "--force"]), TEST_ARGS).unwrap();
        assert!(p.truthy("force"));
        assert_eq!(p.text("force").as_deref(), Some("false,true"));
        // A --no- after a repeated flag replaces the whole list.
        let p = parse_args(&a(&["--force", "--force", "--no-force"]), TEST_ARGS).unwrap();
        assert!(!p.truthy("force"));
        assert_eq!(p.text("force").as_deref(), Some("false"));
        // String: --purpose a --no-purpose reads false, which the TS
        // `args.purpose ? ...` check treats as absent (not "a,false").
        let p = parse_args(&a(&["/w", "--purpose", "a", "--no-purpose"]), TEST_ARGS).unwrap();
        assert!(!p.truthy("purpose"));
        assert_eq!(p.truthy_text("purpose"), None);
        // Its reverse order pairs them: [false, "a"] (verified with citty).
        let p = parse_args(&a(&["/w", "--no-purpose", "--purpose", "a"]), TEST_ARGS).unwrap();
        assert_eq!(p.truthy_text("purpose").as_deref(), Some("false,a"));
    }

    /// In a short-flag group every character but the last gets the literal
    /// boolean `true`; only the last one takes the value.
    #[test]
    fn short_flag_group_only_binds_the_value_to_the_last_character() {
        // `-ab value`: `a` (declared boolean) is true and `value` is not
        // pushed into the positionals.
        let p = parse_args(&a(&["-ab", "value"]), TEST_ARGS).unwrap();
        assert_eq!(p.text("a").as_deref(), Some("true"));
        assert_eq!(p.truthy_text("b").as_deref(), Some("value"));
        // `-a value`: the single flag is the last character, so it takes the
        // word value — a boolean option turns it into a positional.
        let p = parse_args(&a(&["-a", "value"]), TEST_ARGS).unwrap();
        assert_eq!(p.text("a").as_deref(), Some("true"));
        // A bare short flag is the last (only) character with no value:
        // literal true, and nothing becomes a positional.
        let p = parse_args(&a(&["-a"]), TEST_ARGS).unwrap();
        assert_eq!(p.text("a").as_deref(), Some("true"));
        assert_eq!(p.text("path"), None);
        // A group with nothing after it: both characters literal true and
        // no positional.
        let p = parse_args(&a(&["-ab"]), TEST_ARGS).unwrap();
        assert_eq!(p.text("a").as_deref(), Some("true"));
        assert!(p.truthy_text("b").as_deref() == Some("true"));
        assert_eq!(p.text("path"), None);
    }

    #[test]
    fn number_string_follows_javascript() {
        let cases: &[(f64, &str)] = &[
            (1e21, "1e+21"),
            (1e-7, "1e-7"),
            (1e-6, "0.000001"),
            (123456789012345678901.0, "123456789012345680000"),
            (0.1 + 0.2, "0.30000000000000004"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (-1e21, "-1e+21"),
            (100.0, "100"),
            (0.00012345678901234567, "0.00012345678901234567"),
            (1e20, "100000000000000000000"),
            (1.23e21, "1.23e+21"),
            (12345678901234567890.0, "12345678901234567000"),
            (7.0, "7"),
            (-0.0, "0"),
        ];
        for (n, want) in cases {
            assert_eq!(js_number_string(*n), *want, "String({n:?})");
        }
    }

    /// consola/utils `colors`: key presence for NO_COLOR/FORCE_COLOR, Windows
    /// colour unless TERM is dumb, TTY needs a non-empty TERM, CI needs a
    /// classic provider var. The contract runner strips ANSI, so this is
    /// where the probe's answer is pinned.
    #[test]
    fn color_decision_matches_consola_utils() {
        let none = |_: &str| false;
        let some = |name: &str| matches!(name, "FORCE_COLOR" | "CI" | "GITHUB_ACTIONS");
        let no_color = |name: &str| matches!(name, "NO_COLOR" | "FORCE_COLOR");
        let no_args: Vec<String> = vec![];

        // Plain Unix terminal with no env: no colour.
        assert!(!color_decision(none, Some("xterm"), false, false, &no_args));
        // TTY needs TERM set and not dumb.
        assert!(color_decision(none, Some("xterm"), false, true, &no_args));
        assert!(!color_decision(none, None, false, true, &no_args));
        assert!(!color_decision(none, Some(""), false, true, &no_args));
        assert!(!color_decision(none, Some("dumb"), false, true, &no_args));
        // Windows colours unless the terminal is dumb.
        assert!(color_decision(none, None, true, false, &no_args));
        assert!(color_decision(none, Some("xterm"), true, false, &no_args));
        assert!(!color_decision(none, Some("dumb"), true, false, &no_args));
        // CI only colours together with a classic provider var.
        assert!(color_decision(some, None, false, false, &no_args));
        assert!(!color_decision(
            |name| name == "CI",
            None,
            false,
            false,
            &no_args
        ));
        // FORCE_COLOR (even empty) beats a dumb terminal; NO_COLOR beats both.
        assert!(color_decision(some, Some("dumb"), false, false, &no_args));
        assert!(!color_decision(
            no_color,
            Some("xterm"),
            false,
            true,
            &no_args
        ));
        // Argument flags.
        assert!(color_decision(none, None, false, false, &a(&["--color"])));
        assert!(!color_decision(
            some,
            Some("xterm"),
            false,
            true,
            &a(&["--no-color"])
        ));
    }

    const DEF_ARGS: &[ArgDef] = &[
        ArgDef {
            name: "follow",
            kind: ArgKind::Boolean,
            required: false,
            description: "Stream new lines as they arrive. Use --no-follow to print and exit.",
            default: Some("true"),
            alias: None,
        },
        ArgDef {
            name: "lines",
            kind: ArgKind::String,
            required: false,
            description: "How many trailing lines to show before following.",
            default: Some("50"),
            alias: None,
        },
    ];

    const DEF_CMD: CommandDef = CommandDef {
        name: "logs",
        description: "Tail service logs.",
        args: DEF_ARGS,
        subcommands: &[],
        run: None,
    };

    /// citty renders a boolean that defaults to true as `--no-x` and a string
    /// default inline (`--lines="50"`), and neither is ever `(required)`.
    #[test]
    fn defaults_render_like_citty() {
        let out = render_usage(
            &DEF_CMD,
            Some(Parent {
                name: "phantombot",
                version: None,
            }),
            false,
        );
        assert!(out.contains("USAGE `phantombot logs [OPTIONS] `"));
        assert!(out.contains("`--no-follow`"));
        assert!(out.contains("`--lines=\"50\"`"));
        assert!(!out.contains("(required)"));
        assert!(!out.contains("--follow`"));
    }

    /// mri applies the defaults when the flag is absent and an explicit
    /// `--no-follow` still wins.
    #[test]
    fn defaults_are_parsed_and_overridden_like_mri() {
        let p = parse_args(&a(&[]), DEF_ARGS).unwrap();
        assert!(p.truthy("follow"));
        assert_eq!(p.text("follow").as_deref(), Some("true"));
        assert_eq!(p.text("lines").as_deref(), Some("50"));

        let p = parse_args(&a(&["--no-follow", "--lines", "5"]), DEF_ARGS).unwrap();
        assert!(!p.truthy("follow"));
        assert_eq!(p.text("follow").as_deref(), Some("false"));
        assert_eq!(p.text("lines").as_deref(), Some("5"));
    }

    /// A required flag supplied under its alias counts as present (mri sets
    /// aliases before citty validates required arguments).
    #[test]
    fn a_required_flag_supplied_by_alias_satisfies_validation() {
        const ALIASED: &[ArgDef] = &[ArgDef {
            name: "dryrun",
            kind: ArgKind::Boolean,
            required: true,
            description: "Dry run",
            default: None,
            alias: Some("dry-run"),
        }];
        match parse_args(&a(&[]), ALIASED) {
            Err(msg) => assert_eq!(msg, "Missing required argument: --dryrun"),
            Ok(_) => panic!("an absent required flag must fail validation"),
        }
        let p = parse_args(&a(&["--dry-run"]), ALIASED).unwrap();
        assert!(p.truthy("dryrun"));
        assert!(p.truthy("dry-run"));
    }

    /// A positional carrying a default is never required: the default is
    /// used when the caller omits it.
    #[test]
    fn a_positional_default_replaces_the_missing_argument_error() {
        const POS: &[ArgDef] = &[ArgDef {
            name: "mode",
            kind: ArgKind::Positional,
            required: true,
            description: "Mode",
            default: Some("auto"),
            alias: None,
        }];
        let p = parse_args(&a(&[]), POS).unwrap();
        assert_eq!(p.text("mode").as_deref(), Some("auto"));
        let p = parse_args(&a(&["manual"]), POS).unwrap();
        assert_eq!(p.text("mode").as_deref(), Some("manual"));
    }
}
