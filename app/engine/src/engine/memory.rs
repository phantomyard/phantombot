//! `persona.memory.*`: search, capture and refresh of one persona's memory.

use serde_json::{json, Map, Value};

use super::{internal, invalid, turn::CONVERSATION_PREFIX, write_failed, Persona, Result};
use crate::{
    js,
    memory::{
        capture::{capture_for, Capture},
        config::{Embeddings, SearchConfig},
        index_path,
        index_refresh::{refresh_persona_index, RefreshPersonaIndexInput},
        search_persona, SearchInput,
    },
    vault::capture_output,
};

/// The fields of a hit an application sees, in `MemoryHit` order.
const HIT_FIELDS: &[&str] = &[
    "path", "scope", "ftsScore", "vecScore", "rrfScore", "expanded", "snippet",
];

impl Persona<'_> {
    /// `memory.search(query, { limit, scope })`: the hits, best first.
    pub fn search_memory(&self, query: &str, options: &Map<String, Value>) -> Result<Value> {
        if js::trim(query).is_empty() {
            return Err(invalid("query must be a non-empty string"));
        }
        let limit = match options.get("limit") {
            None => 5.0,
            Some(n) => n
                .as_f64()
                .ok_or_else(|| invalid("limit must be a number"))?,
        };
        let scope = match options.get("scope").map(Value::as_str) {
            None => None,
            Some(Some(scope @ ("memory" | "kb" | "turns" | "all"))) => Some(scope.to_owned()),
            Some(_) => return Err(invalid("scope must be memory, kb, turns or all")),
        };
        let input = SearchInput {
            query: query.to_owned(),
            scope,
            limit: limit.clamp(1.0, 50.0) as usize,
            persona: None,
        };
        self.run(|| {
            let (config, dir) = self.home()?;
            let config = SearchConfig::of(&config);
            let (code, out, err) =
                capture_output(|| search_persona(&config, &self.name, &dir, &input));
            if code != 0 {
                return Err(invalid(reason(&err, "memory search failed")));
            }
            let found: Value = serde_json::from_str(&out).map_err(internal)?;
            let hits = found["results"].as_array().into_iter().flatten();
            let seen = |hit: &Value| -> Value {
                let fields = HIT_FIELDS.iter();
                let kept = fields.filter_map(|key| Some((key.to_string(), hit.get(key)?.clone())));
                kept.collect()
            };
            Ok(hits.map(seen).collect())
        })
    }

    /// `memory.capture(text, { tags, conversation })`: file one tagged note.
    pub fn capture_memory(&self, text: &str, options: &Map<String, Value>) -> Result<()> {
        if js::trim(text).is_empty() {
            return Err(invalid("text must be a non-empty string"));
        }
        let tags = options.get("tags").cloned().unwrap_or(json!([]));
        let tags: Vec<String> = serde_json::from_value(tags)
            .ok()
            .filter(|tags: &Vec<String>| {
                let word = |t: &String| !t.is_empty() && t.bytes().all(|b| b.is_ascii_lowercase());
                tags.iter().all(word)
            })
            .ok_or_else(|| invalid("tags are lowercase words, e.g. 'decision'"))?;
        let conversation = match options.get("conversation") {
            None => "default",
            Some(key) => key
                .as_str()
                .ok_or_else(|| invalid("conversation must be a string"))?,
        };
        let note = Capture {
            text: text.to_owned(),
            tags,
            persona: None,
            conversation: Some(format!("{CONVERSATION_PREFIX}{conversation}")),
        };
        // Like every write, never into a persona that is being deleted.
        self.engine.change(&self.name, || {
            let (config, dir) = self.home()?;
            let config = SearchConfig::of(&config);
            let (code, _, err) = capture_output(|| capture_for(&config, &self.name, &dir, &note));
            match code {
                0 => Ok(()),
                // No tag, or one no drawer takes. TypeScript calls this
                // `persona_not_found`, which it is not.
                2 => Err(invalid(reason(&err, "memory capture refused"))),
                _ => Err(write_failed(reason(&err, "memory capture failed"))),
            }
        })
    }

    /// `memory.refresh()`: index what changed and embed what is new. A failure
    /// is in the answer's `error`.
    pub fn refresh_memory(&self) -> Result<Value> {
        self.run(|| {
            let (config, dir) = self.home()?;
            let done = refresh_persona_index(&RefreshPersonaIndexInput {
                embeddings: &Embeddings::of(&config),
                persona_dir: &dir,
                index_path: &index_path(&self.name),
                no_embed: false,
            });
            let mut out = json!({
                "indexed": done.indexed,
                "removed": done.removed,
                "embedded": done.embedded,
                "embedFailed": done.embed_failed,
            });
            if let Some(error) = done.error {
                out["error"] = json!(error);
            }
            Ok(out)
        })
    }
}

fn reason(printed: &str, fallback: &str) -> String {
    match js::trim(printed) {
        "" => fallback.to_owned(),
        text => text.to_owned(),
    }
}
