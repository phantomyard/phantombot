//! `phantombot reply-mode <text|voice|default>` (src/cli/replyMode.ts),
//! ported (R7).
//!
//! Sets or clears this turn's text/voice reply override for one conversation
//! (src/lib/replyMode.ts): a small JSON object under the state directory,
//! keyed by `<persona>\0<conversation>`, each entry `{ mode, touchedAt }`.
//! The file is rewritten atomically (temp file + rename), because a torn
//! overrides file makes the reader throw and drops every inbound message.
//!
//! A bad mode or a missing persona/conversation was a plain `throw new
//! Error(...)` in the TypeScript CLI; citty's `runMain` prints it twice
//! through consola (`show_thrown` in [`crate::cli`]). Behind
//! `PHANTOMYARD_CONTRACT_ROUTE=reply-mode` until R9 (app/PLAN.md).

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::js;
use crate::paths;
use crate::version;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const ARGS: &[ArgDef] = &[
    ArgDef {
        name: "mode",
        kind: ArgKind::Positional,
        default: None,
        alias: None,
        required: true,
        description: "text, voice, or default",
    },
    ArgDef {
        name: "conversation",
        kind: ArgKind::String,
        default: None,
        alias: None,
        required: false,
        description: "Conversation key. Defaults to PHANTOMBOT_CONVERSATION when run by a harness.",
    },
    ArgDef {
        name: "persona",
        kind: ArgKind::String,
        default: None,
        alias: None,
        required: false,
        description: "Persona key. Defaults to PHANTOMBOT_PERSONA when run by a harness.",
    },
];

const REPLY_MODE: CommandDef = CommandDef {
    name: "reply-mode",
    description: "Set or clear this turn's text/voice reply override.",
    args: ARGS,
    subcommands: &[],
    run: Some(apply),
};

/// `reply-mode <args…>` (without the leading `reply-mode`).
pub fn run(args: &[String]) -> Option<i32> {
    Some(cli::run_command(
        &REPLY_MODE,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    ))
}

/// `process.env.<name>` in the `||` chain: an empty value is falsy in
/// JavaScript and falls through to the missing-value error.
fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `normalizeReplyModeRequest(String(mode).toLowerCase())`: `Some("text")`,
/// `Some("voice")` or `Some("default")` (clear); `None` is the error.
fn normalize_request(raw: &str) -> Option<&'static str> {
    match raw.to_lowercase().as_str() {
        "text" => Some("text"),
        "voice" => Some("voice"),
        "default" | "clear" | "auto" | "disable" | "disabled" => Some("default"),
        _ => None,
    }
}

fn apply(a: &Parsed) -> i32 {
    let persona = a
        .truthy_text("persona")
        .or_else(|| env_value("PHANTOMBOT_PERSONA"));
    let conversation = a
        .truthy_text("conversation")
        .or_else(|| env_value("PHANTOMBOT_CONVERSATION"));
    let (Some(persona), Some(conversation)) = (persona, conversation) else {
        return fail("reply-mode needs --persona/--conversation or PHANTOMBOT_PERSONA/PHANTOMBOT_CONVERSATION");
    };
    let Some(mode) = normalize_request(&a.text("mode").unwrap_or_default()) else {
        return fail("mode must be one of: text, voice, default, disable");
    };
    let path = state_path();
    let mut state = match load(&path) {
        Ok(e) => e,
        Err(e) => return fail(&e),
    };
    let key = format!("{persona}\u{0}{conversation}");
    // A state file holding a JSON array is kept as that array by TypeScript
    // (`typeof [] === "object"`): assigning or deleting a named key on it is
    // invisible to JSON.stringify, so the file stays as it was and the
    // command still reports success.
    if let State::Map(entries) = &mut state {
        if mode == "default" {
            entries.retain(|(k, _)| *k != key);
        } else {
            let entry = Json::Obj(vec![
                ("mode".into(), Json::Str(mode.into())),
                ("touchedAt".into(), Json::Str(js::iso(js::now_ms()))),
            ]);
            match entries.iter_mut().find(|(k, _)| *k == key) {
                Some((_, old)) => *old = entry,
                None => entries.push((key.clone(), entry)),
            }
        }
    }
    if let Err(e) = save(&path, &state) {
        return fail(&e);
    }
    if mode == "default" {
        out("reply mode override cleared\n");
    } else {
        out(&format!("reply mode override set to {mode}\n"));
    }
    0
}

fn fail(message: &str) -> i32 {
    cli::show_thrown(message);
    1
}

fn out(text: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(text.as_bytes());
    let _ = o.flush();
}

/// `replyModeStatePath()`.
fn state_path() -> PathBuf {
    paths::host_location("PHANTOMBOT_REPLY_MODE_STATE", || {
        paths::join(&paths::xdg_state_home(), "phantombot").join("reply-mode-overrides.json")
    })
}

// --- the state file, as JavaScript sees it ---------------------------------
//
// JSON.parse keeps object members in insertion order and JSON.stringify
// writes them back in that order, so the file is an ordered object tree;
// serde_json's default map sorts keys, which would reorder a hand-edited
// file. A tiny ordered DOM over serde_json's parser keeps JavaScript's order.

#[derive(Clone, Debug)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl fmt::Display for Json {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_json(self, 0, f)
    }
}

fn write_json(v: &Json, depth: usize, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let pad = |n: usize| "  ".repeat(n);
    match v {
        Json::Null => f.write_str("null"),
        Json::Bool(b) => write!(f, "{b}"),
        Json::Num(n) => {
            if n.fract() == 0.0 && n.abs() < 1e21 {
                write!(f, "{n:.0}")
            } else {
                write!(f, "{n}")
            }
        }
        // serde_json's string escaping matches JSON.stringify for the text a
        // state file can hold (it differs only on lone surrogates).
        Json::Str(s) => f.write_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())),
        Json::Arr(items) if items.is_empty() => f.write_str("[]"),
        Json::Arr(items) => {
            f.write_str("[\n")?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    f.write_str(",\n")?;
                }
                f.write_str(&pad(depth + 1))?;
                write_json(item, depth + 1, f)?;
            }
            write!(f, "\n{}]", pad(depth))
        }
        Json::Obj(entries) if entries.is_empty() => f.write_str("{}"),
        Json::Obj(entries) => {
            f.write_str("{\n")?;
            for (i, (k, val)) in entries.iter().enumerate() {
                if i > 0 {
                    f.write_str(",\n")?;
                }
                f.write_str(&pad(depth + 1))?;
                f.write_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()))?;
                f.write_str(": ")?;
                write_json(val, depth + 1, f)?;
            }
            write!(f, "\n{}}}", pad(depth))
        }
    }
}

struct Ordered(Json);

impl<'de> serde::Deserialize<'de> for Ordered {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_unit<E>(self) -> Result<Ordered, E> {
                Ok(Ordered(Json::Null))
            }
            fn visit_none<E>(self) -> Result<Ordered, E> {
                Ok(Ordered(Json::Null))
            }
            fn visit_bool<E>(self, b: bool) -> Result<Ordered, E> {
                Ok(Ordered(Json::Bool(b)))
            }
            fn visit_i64<E>(self, n: i64) -> Result<Ordered, E> {
                Ok(Ordered(Json::Num(n as f64)))
            }
            fn visit_u64<E>(self, n: u64) -> Result<Ordered, E> {
                Ok(Ordered(Json::Num(n as f64)))
            }
            fn visit_f64<E>(self, n: f64) -> Result<Ordered, E> {
                Ok(Ordered(Json::Num(n)))
            }
            fn visit_str<E>(self, s: &str) -> Result<Ordered, E> {
                Ok(Ordered(Json::Str(s.to_string())))
            }
            fn visit_string<E>(self, s: String) -> Result<Ordered, E> {
                Ok(Ordered(Json::Str(s)))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Ordered, A::Error> {
                let mut items = Vec::new();
                while let Some(Ordered(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Ordered(Json::Arr(items)))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Ordered, A::Error> {
                let mut entries = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    let Ordered(val) = map.next_value()?;
                    // JSON.parse: a repeated key keeps its first position and
                    // takes the last value.
                    match entries
                        .iter_mut()
                        .find(|(k, _): &&mut (String, Json)| *k == key)
                    {
                        Some((_, old)) => *old = val,
                        None => entries.push((key, val)),
                    }
                }
                Ok(Ordered(Json::Obj(entries)))
            }
        }
        d.deserialize_any(V)
    }
}

/// The state file as JavaScript holds it: an object map, or a JSON array
/// (which `typeof === "object"` keeps as-is and which JSON.stringify writes
/// back without named-key edits).
#[derive(Clone, Debug)]
enum State {
    Map(Vec<(String, Json)>),
    Seq(Vec<Json>),
}

/// `load(path)`: the override map, `{}` when the file does not exist. Any
/// other read or parse failure is an error (the reader would throw too).
fn load(path: &Path) -> Result<State, String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::Map(Vec::new())),
        Err(e) => return Err(e.to_string()),
    };
    let Ordered(v) = serde_json::from_str::<Ordered>(&text).map_err(|e| e.to_string())?;
    Ok(match v {
        Json::Obj(entries) => State::Map(entries),
        Json::Arr(items) => State::Seq(items),
        // TypeScript casts whatever JSON.parse returned and writes back only
        // what JSON.stringify sees; anything but an object reads as empty.
        _ => State::Map(Vec::new()),
    })
}

/// `save`: `mkdir -p`, write a sibling temp file, fsync, rename over the
/// target (writeFileAtomic in src/lib/io.ts).
fn save(path: &Path, state: &State) -> Result<(), String> {
    let root = match state {
        State::Map(entries) => Json::Obj(entries.clone()),
        State::Seq(items) => Json::Arr(items.clone()),
    };
    let body = format!("{}\n", root);
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
    }
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.to_string_lossy(),
        std::process::id(),
        js::now_ms() as u64
    ));
    let write = || -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    };
    if let Err(e) = write() {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_request_matches_the_typescript_table() {
        assert_eq!(normalize_request("text"), Some("text"));
        assert_eq!(normalize_request("VOICE"), Some("voice"));
        assert_eq!(normalize_request("default"), Some("default"));
        assert_eq!(normalize_request("clear"), Some("default"));
        assert_eq!(normalize_request("auto"), Some("default"));
        assert_eq!(normalize_request("disable"), Some("default"));
        assert_eq!(normalize_request("disabled"), Some("default"));
        assert_eq!(normalize_request("loud"), None);
        assert_eq!(normalize_request("text "), None);
        assert_eq!(normalize_request(""), None);
    }

    #[test]
    fn state_file_round_trips_in_insertion_order() {
        let dir = std::env::temp_dir().join(format!("reply-mode-test-{}", std::process::id()));
        let path = dir.join("reply-mode-overrides.json");
        let _ = fs::remove_dir_all(&dir);
        let entries = vec![
            (
                "p\u{0}z".to_string(),
                Json::Obj(vec![
                    ("mode".into(), Json::Str("voice".into())),
                    (
                        "touchedAt".into(),
                        Json::Str("2026-12-21T00:00:00.000Z".into()),
                    ),
                ]),
            ),
            (
                "p\u{0}a".to_string(),
                Json::Obj(vec![
                    ("mode".into(), Json::Str("text".into())),
                    (
                        "touchedAt".into(),
                        Json::Str("2026-12-21T00:00:01.000Z".into()),
                    ),
                ]),
            ),
        ];
        save(&path, &State::Map(entries)).unwrap();
        let State::Map(got) = load(&path).unwrap() else {
            panic!("object file must load as a map");
        };
        let names: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, vec!["p\u{0}z", "p\u{0}a"]);
        let body = fs::read_to_string(&path).unwrap();
        assert!(
            body.starts_with("{\n  \"p\\u0000z\": {\n    \"mode\": \"voice\",\n"),
            "{body}"
        );
        assert!(body.ends_with("}\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_file_holding_an_array_loads_and_saves_as_that_array() {
        let dir = std::env::temp_dir().join(format!("reply-mode-arr-{}", std::process::id()));
        let path = dir.join("reply-mode-overrides.json");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "[1, \"two\"]").unwrap();
        let state = load(&path).unwrap();
        assert!(matches!(state, State::Seq(_)));
        save(&path, &state).unwrap();
        // JSON.stringify([1, "two"], null, 2) keeps the array untouched.
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[\n  1,\n  \"two\"\n]\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
