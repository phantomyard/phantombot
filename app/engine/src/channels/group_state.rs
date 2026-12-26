//! What a phantom remembers about its PhantomChat groups across a restart
//! (`src/channels/phantomchat/groupState.ts`): each group's name, the member
//! list it was last shown, the current roster, and whether the phantom was
//! removed from it. One small file per persona,
//! `<personaDir>/phantomchat-groups.json`. Losing it costs a missing name and
//! one missed "changed since" line, so every failure is logged and survived.
//!
//! `groupLabel` and `sanitizeEnvelopeField` (`src/channels/core/groupContext.ts`,
//! `src/channels/telegram/parse.ts`) are ported locally because those modules
//! are not in this tree yet; the tests pin the TS behaviour.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use icu_properties::props::GeneralCategory;
use icu_properties::CodePointMapData;
use serde_json::json;

use crate::js;
use crate::log;
use crate::tui::markdown::js_space;

/// The file, inside the persona's agent dir.
pub const GROUP_STATE_FILE: &str = "phantomchat-groups.json";
/// Groups remembered; past this the longest-untouched one is forgotten.
const GROUPS_MAX: usize = 500;
/// Cap on a group name as stored and as shown (`GROUP_NAME_MAX`).
const GROUP_NAME_MAX: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupKind {
    Session,
    Group,
}

impl GroupKind {
    pub fn as_str(self) -> &'static str {
        match self {
            GroupKind::Session => "session",
            GroupKind::Group => "group",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct GroupState {
    /// Stored name (sanitised and capped) and the event time it carried.
    name: Option<String>,
    name_at: Option<f64>,
    /// Member hexes as of the last turn this phantom took here.
    seen: Option<Vec<String>>,
    /// The CURRENT member hexes, kept up to date from membership controls and
    /// messages — not just what a turn last showed.
    roster: Option<Vec<String>>,
    /// Source-event time of the last FULL member list in unix MILLISECONDS.
    roster_at: Option<f64>,
    /// Per-member removal times (member hex -> unix MILLISECONDS), kept apart
    /// from `roster_at` so one member's removal cannot look older than the list.
    removed_at: Option<Vec<(String, f64)>>,
    /// The conversation's class, from the principal's `group_create`.
    kind: Option<GroupKind>,
    /// Turns this phantom has taken here.
    turns: Option<u32>,
    /// The title when the retitle nudge was first given.
    nudged_name: Option<String>,
    /// The admin removed THIS phantom from the group.
    left: bool,
    /// The admin deleted the group for everyone (`group_delete`): written by
    /// `group_control` alongside the membership it also keeps here and carried
    /// back unchanged so this store never erases it on a rewrite.
    deleted_at: Option<f64>,
    /// Persisted member order, as a JS object keeps it: a spread update keeps
    /// an existing key's position and appends a new one, and a destructuring
    /// delete drops the position too. Only the file bytes depend on it.
    order: Vec<&'static str>,
}

impl GroupState {
    /// A spread update `{ ...prev, <field>: value }`: a new key lands at the
    /// end, an existing one keeps its position.
    fn touch(&mut self, field: &'static str) {
        if !self.order.contains(&field) {
            self.order.push(field);
        }
    }

    /// A destructuring delete `const { <field>: _drop, ...rest } = prev`.
    fn drop_field(&mut self, field: &'static str) {
        self.order.retain(|f| *f != field);
    }
}

/// The persisted key for a conversation: the live listener keys by the raw
/// conversation id (`group:<id>`) while a task or environment carries the
/// persona-facing key (`phantomchat:group:<id>`); both name the same group.
pub fn group_state_key(conversation_id: &str) -> &str {
    match conversation_id.strip_prefix("phantomchat:") {
        Some(rest) => rest,
        None => conversation_id,
    }
}

/// One safe line: no control characters, no brackets, capped (`groupLabel`).
fn sanitize_envelope_field(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if js_space(c) {
            if !in_space {
                collapsed.push(' ');
                in_space = true;
            }
        } else {
            in_space = false;
            match c {
                '[' => collapsed.push('\u{FF3B}'),
                ']' => collapsed.push('\u{FF3D}'),
                _ => collapsed.push(c),
            }
        }
    }
    js::trim(&collapsed).to_string()
}

fn gc() -> icu_properties::CodePointMapDataBorrowed<'static, GeneralCategory> {
    CodePointMapData::<GeneralCategory>::new()
}

fn is_control_category(c: char) -> bool {
    matches!(
        gc().get(c),
        GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
    )
}

fn group_label(text: &str, max: usize) -> String {
    let mut spaced = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if is_control_category(c) {
            if !in_run {
                spaced.push(' ');
                in_run = true;
            }
        } else {
            in_run = false;
            spaced.push(c);
        }
    }
    let clean = sanitize_envelope_field(&spaced);
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() > max {
        let mut out: String = chars[..max].iter().collect();
        out.push('\u{2026}');
        out
    } else {
        clean
    }
}

// --- the state file, as JavaScript sees it ---------------------------------
//
// JSON.parse keeps object members in insertion order and JSON.stringify writes
// them back in that order. serde_json's default map sorts keys, so a tiny
// ordered DOM over serde_json's parser keeps JavaScript's order.

#[derive(Clone, Debug)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

struct Ordered(Json);

impl<'de> serde::Deserialize<'de> for Ordered {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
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
                let mut entries: Vec<(String, Json)> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    let Ordered(val) = map.next_value()?;
                    // JSON.parse: a repeated key keeps its first position and
                    // takes the last value.
                    match entries.iter_mut().find(|(k, _)| *k == key) {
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

/// `JSON.stringify`'s number rendering for the values a state file can hold.
fn json_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        format!("{n}")
    }
}

fn write_compact(v: &Json, out: &mut String) {
    match v {
        Json::Null => out.push_str("null"),
        Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Json::Num(n) => out.push_str(&json_number(*n)),
        Json::Str(s) => out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())),
        Json::Arr(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(item, out);
            }
            out.push(']');
        }
        Json::Obj(entries) => {
            out.push('{');
            for (i, (k, val)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                out.push(':');
                write_compact(val, out);
            }
            out.push('}');
        }
    }
}

/// `Object.entries`: an object's members, or an array's indices.
fn entries_of(v: &Json) -> Vec<(String, &Json)> {
    match v {
        Json::Obj(entries) => entries.iter().map(|(k, v)| (k.clone(), v)).collect(),
        Json::Arr(items) => items
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => Vec::new(),
    }
}

fn finite_number(v: &Json) -> Option<f64> {
    match v {
        Json::Num(n) if n.is_finite() => Some(*n),
        _ => None,
    }
}

fn string_array(v: &Json) -> Option<Vec<String>> {
    match v {
        Json::Arr(items) => Some(
            items
                .iter()
                .filter_map(|i| match i {
                    Json::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    }
}

fn load_state(raw: &Json) -> GroupState {
    let mut st = GroupState::default();
    let Json::Obj(fields) = raw else {
        // `typeof [] === "object"`: an array passes the guard and yields the
        // default state.
        return st;
    };
    let get = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    if let (Some(Json::Str(name)), Some(at)) = (get("name"), get("nameAt").and_then(finite_number))
    {
        st.name = Some(group_label(name, GROUP_NAME_MAX));
        st.name_at = Some(at);
    }
    if let Some(v) = get("seen") {
        st.seen = string_array(v);
    }
    if let Some(v) = get("roster") {
        st.roster = string_array(v);
    }
    if let Some(at) = get("rosterAt").and_then(finite_number) {
        st.roster_at = Some(at);
    }
    if let Some(rem) = get("removedAt") {
        if matches!(rem, Json::Obj(_) | Json::Arr(_)) {
            let mut pairs: Vec<(String, f64)> = Vec::new();
            for (k, v) in entries_of(rem) {
                if let Some(n) = finite_number(v) {
                    let hex = k.to_lowercase();
                    match pairs.iter_mut().find(|(kk, _)| *kk == hex) {
                        Some((_, old)) => *old = n,
                        None => pairs.push((hex, n)),
                    }
                }
            }
            st.removed_at = Some(pairs);
        }
    }
    if let Some(Json::Str(kind)) = get("kind") {
        st.kind = match kind.as_str() {
            "session" => Some(GroupKind::Session),
            "group" => Some(GroupKind::Group),
            _ => None,
        };
    }
    if let Some(turns) = get("turns").and_then(finite_number) {
        if turns.fract() == 0.0 && turns > 0.0 {
            st.turns = Some(turns as u32);
        }
    }
    if let Some(Json::Str(name)) = get("nudgedName") {
        st.nudged_name = Some(name.clone());
    }
    if matches!(get("left"), Some(Json::Bool(true))) {
        st.left = true;
    }
    if let Some(at) = get("deletedAt").and_then(finite_number) {
        st.deleted_at = Some(at);
    }
    // The TS load rebuilds each entry as one object literal, so a freshly
    // loaded state always carries the fields in that literal's order.
    if st.name.is_some() {
        st.order.push("name");
    }
    if st.name_at.is_some() {
        st.order.push("nameAt");
    }
    if st.seen.is_some() {
        st.order.push("seen");
    }
    if st.roster.is_some() {
        st.order.push("roster");
    }
    if st.roster_at.is_some() {
        st.order.push("rosterAt");
    }
    if st.removed_at.is_some() {
        st.order.push("removedAt");
    }
    if st.kind.is_some() {
        st.order.push("kind");
    }
    if st.turns.is_some() {
        st.order.push("turns");
    }
    if st.nudged_name.is_some() {
        st.order.push("nudgedName");
    }
    if st.left {
        st.order.push("left");
    }
    st
}

fn field_json(st: &GroupState, field: &str) -> Option<Json> {
    match field {
        "name" => st.name.as_ref().map(|n| Json::Str(n.clone())),
        "nameAt" => st.name_at.map(Json::Num),
        "seen" => st
            .seen
            .as_ref()
            .map(|s| Json::Arr(s.iter().cloned().map(Json::Str).collect())),
        "roster" => st
            .roster
            .as_ref()
            .map(|s| Json::Arr(s.iter().cloned().map(Json::Str).collect())),
        "rosterAt" => st.roster_at.map(Json::Num),
        "removedAt" => st.removed_at.as_ref().map(|removed| {
            Json::Obj(
                removed
                    .iter()
                    .map(|(k, v)| (k.clone(), Json::Num(*v)))
                    .collect(),
            )
        }),
        "kind" => st.kind.map(|k| Json::Str(k.as_str().into())),
        "turns" => st.turns.map(|t| Json::Num(t as f64)),
        "nudgedName" => st.nudged_name.as_ref().map(|n| Json::Str(n.clone())),
        "left" => st.left.then_some(Json::Bool(true)),
        _ => None,
    }
}

/// The persisted entry: the fields in the order a JS object holds them, so the
/// file bytes match `JSON.stringify` of the TS store.
fn state_json(st: &GroupState) -> Json {
    let mut fields: Vec<(String, Json)> = Vec::new();
    // `name` is written together with `nameAt` (both or neither).
    let mut emitted: Vec<&str> = Vec::new();
    for field in &st.order {
        let skip = *field == "name" && st.name_at.is_none()
            || *field == "nameAt" && st.name.is_none()
            || emitted.contains(field);
        if skip {
            continue;
        }
        if let Some(v) = field_json(st, field) {
            fields.push(((*field).to_string(), v));
            emitted.push(field);
        }
    }
    // Defensive: a field present with no recorded position still lands.
    for field in [
        "name",
        "nameAt",
        "seen",
        "roster",
        "rosterAt",
        "removedAt",
        "kind",
        "turns",
        "nudgedName",
        "left",
    ] {
        if emitted.contains(&field) || field == "nameAt" && st.name.is_none() {
            continue;
        }
        if let Some(v) = field_json(st, field) {
            fields.push((field.to_string(), v));
        }
    }
    if let Some(at) = st.deleted_at {
        fields.push(("deletedAt".to_string(), Json::Num(at)));
    }
    Json::Obj(fields)
}

fn same_set(a: &[String], b: &[String]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    b.iter().all(|h| a.iter().any(|x| x == h))
}

fn same_times(a: Option<&[(String, f64)]>, b: Option<&[(String, f64)]>) -> bool {
    let a = a.unwrap_or(&[]);
    let b = b.unwrap_or(&[]);
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(k, v)| {
        b.iter()
            .find(|(bk, _)| bk == k)
            .is_some_and(|(_, bv)| bv == v)
    })
}

pub struct GroupStateStore {
    groups: Vec<(String, GroupState)>,
    path: PathBuf,
}

/// Serialises read-modify-write cycles on the persona's group-state file. The
/// transport updates membership from the receive task while a turn worker
/// records the name, the seen list and the turn count; without one lock, a
/// writer could put back a stale snapshot of the other's fields.
pub(crate) static GROUP_STATE_WRITE: Mutex<()> = Mutex::new(());

pub(crate) fn lock_group_state() -> std::sync::MutexGuard<'static, ()> {
    GROUP_STATE_WRITE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record the name and class a principal's naming control states
/// (`noteGroupName`, server.ts:575-582). `at` is the control's `created_at` in
/// unix SECONDS, the unit `set_name` orders by.
pub fn record_group_name(
    persona_dir: &Path,
    group_id: &str,
    name: &str,
    at: f64,
    kind: Option<GroupKind>,
) {
    let _guard = lock_group_state();
    let conversation = format!("phantomchat:group:{group_id}");
    let mut store = GroupStateStore::new(persona_dir);
    store.set_name(&conversation, name, at);
    if let Some(kind) = kind {
        store.set_kind(&conversation, kind);
    }
}

impl GroupStateStore {
    /// `new GroupStateStore(agentDir)`.
    pub fn new(agent_dir: &Path) -> Self {
        let path = agent_dir.join(GROUP_STATE_FILE);
        let mut store = GroupStateStore {
            groups: Vec::new(),
            path,
        };
        let text = match fs::read_to_string(&store.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return store,
            Err(e) => {
                log::warn(
                    "phantomchat: group state unreadable, starting empty",
                    &[("error", json!(e.to_string()))],
                );
                return store;
            }
        };
        let parsed = match serde_json::from_str::<Ordered>(&text) {
            Ok(Ordered(v)) => v,
            Err(e) => {
                log::warn(
                    "phantomchat: group state unreadable, starting empty",
                    &[("error", json!(e.to_string()))],
                );
                return store;
            }
        };
        for (id, raw) in entries_of(&parsed) {
            if matches!(
                raw,
                Json::Null | Json::Bool(_) | Json::Num(_) | Json::Str(_)
            ) {
                continue;
            }
            let state = load_state(raw);
            let key = group_state_key(&id).to_string();
            // A repeated key in the file keeps its first position and takes the
            // later value (Map.set on an existing key).
            match store.groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, old)) => *old = state,
                None => store.groups.push((key, state)),
            }
        }
        store
    }

    fn get(&self, conversation_id: &str) -> Option<&GroupState> {
        let key = group_state_key(conversation_id);
        self.groups.iter().find(|(k, _)| k == key).map(|(_, s)| s)
    }

    pub fn name(&self, conversation_id: &str) -> Option<&str> {
        self.get(conversation_id)?.name.as_deref()
    }

    pub fn seen(&self, conversation_id: &str) -> Option<&[String]> {
        self.get(conversation_id)?.seen.as_deref()
    }

    /// The current roster (updated on membership changes), if known.
    pub fn roster(&self, conversation_id: &str) -> Option<&[String]> {
        self.get(conversation_id)?.roster.as_deref()
    }

    /// The source-event time `roster` was recorded at, when it was stamped.
    pub fn roster_at(&self, conversation_id: &str) -> Option<f64> {
        self.get(conversation_id)?.roster_at
    }

    /// Per-member removal times recorded for a group (member hex -> unix ms).
    pub fn removals(&self, conversation_id: &str) -> Option<&[(String, f64)]> {
        self.get(conversation_id)?.removed_at.as_deref()
    }

    /// Record one member's removal at `at` (unix ms) and drop them from the
    /// stored roster. Returns true when the stored roster changed.
    pub fn apply_removal(&mut self, conversation_id: &str, member_hex: &str, at: f64) -> bool {
        let Some(prev) = self.get(conversation_id).cloned() else {
            return false;
        };
        // A group last written before `roster` existed holds only the member
        // list a turn was shown (`seen`); a removal applies to it and
        // materialises a real roster from it.
        let base = prev.roster.clone().or_else(|| prev.seen.clone());
        let Some(base) = base else {
            return false;
        };
        if let Some(roster_at) = prev.roster_at {
            if at < roster_at {
                return false;
            }
        }
        let hex = member_hex.to_lowercase();
        let mut removed_at = prev.removed_at.clone().unwrap_or_default();
        let previous = removed_at
            .iter()
            .find(|(k, _)| *k == hex)
            .map(|(_, t)| *t)
            .unwrap_or(f64::NEG_INFINITY);
        if at <= previous {
            return false;
        }
        match removed_at.iter_mut().find(|(k, _)| *k == hex) {
            Some((_, old)) => *old = at,
            None => removed_at.push((hex.clone(), at)),
        }
        let roster: Vec<String> = base
            .iter()
            .filter(|h| h.to_lowercase() != hex)
            .cloned()
            .collect();
        let mut next = prev;
        if roster.len() == base.len() {
            if next.roster.is_some() {
                // Not on the list (already out), but keep the time so an older
                // full list arriving later cannot put them back.
                next.removed_at = Some(removed_at);
                next.touch("removedAt");
                self.put(conversation_id, next);
                return false;
            }
            // Legacy snapshot without the member: promote it to a roster so the
            // recipient list stops falling back to the stale `seen`.
            next.roster = Some(roster);
            next.removed_at = Some(removed_at);
            next.touch("roster");
            next.touch("removedAt");
            self.put(conversation_id, next);
            return true;
        }
        next.roster = Some(roster);
        next.removed_at = Some(removed_at);
        next.touch("roster");
        next.touch("removedAt");
        self.put(conversation_id, next);
        true
    }

    /// Record the current member list, independent of what a turn was shown.
    /// `at` is the source-event time of the FULL list; an unstamped list clears
    /// the stamp. Per-member removals older than `at` are superseded and
    /// dropped.
    pub fn set_roster(&mut self, conversation_id: &str, members: &[String], at: Option<f64>) {
        let prev = self.get(conversation_id).cloned().unwrap_or_default();
        let kept: Vec<(String, f64)> = prev
            .removed_at
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, t)| at.is_none_or(|stamp| *t >= stamp))
            .collect();
        let removed_at = if kept.is_empty() { None } else { Some(kept) };
        if prev.roster.as_ref().is_some_and(|r| same_set(r, members))
            && prev.roster_at == at
            && same_times(prev.removed_at.as_deref(), removed_at.as_deref())
        {
            return;
        }
        let mut next = GroupState {
            roster: Some(members.to_vec()),
            roster_at: at,
            removed_at,
            ..prev
        };
        // `const { rosterAt, removedAt, ...rest } = prev` then `roster`,
        // `rosterAt`, `removedAt` re-added in that order: the two dropped ones
        // land at the end, an existing `roster` keeps its slot.
        next.drop_field("rosterAt");
        next.drop_field("removedAt");
        next.touch("roster");
        if next.roster_at.is_some() {
            next.touch("rosterAt");
        }
        if next.removed_at.is_some() {
            next.touch("removedAt");
        }
        self.put(conversation_id, next);
    }

    pub fn kind(&self, conversation_id: &str) -> Option<GroupKind> {
        self.get(conversation_id)?.kind
    }

    pub fn set_kind(&mut self, conversation_id: &str, kind: GroupKind) {
        let prev = self.get(conversation_id).cloned().unwrap_or_default();
        if prev.kind == Some(kind) {
            return;
        }
        let mut next = GroupState {
            kind: Some(kind),
            ..prev
        };
        next.touch("kind");
        self.put(conversation_id, next);
    }

    /// Count one turn here; returns the new count (1 on the first).
    pub fn count_turn(&mut self, conversation_id: &str) -> u32 {
        let prev = self.get(conversation_id).cloned().unwrap_or_default();
        let turns = prev.turns.unwrap_or(0) + 1;
        let mut next = GroupState {
            turns: Some(turns),
            ..prev
        };
        next.touch("turns");
        self.put(conversation_id, next);
        turns
    }

    pub fn nudged_name(&self, conversation_id: &str) -> Option<&str> {
        self.get(conversation_id)?.nudged_name.as_deref()
    }

    pub fn set_nudged_name(&mut self, conversation_id: &str, name: &str) {
        let prev = self.get(conversation_id).cloned().unwrap_or_default();
        if prev.nudged_name.as_deref() == Some(name) {
            return;
        }
        let mut next = GroupState {
            nudged_name: Some(name.to_string()),
            ..prev
        };
        next.touch("nudgedName");
        self.put(conversation_id, next);
    }

    pub fn set_name(&mut self, conversation_id: &str, name: &str, at: f64) {
        let label = group_label(name, GROUP_NAME_MAX);
        if label.is_empty() {
            return;
        }
        let prev = self.get(conversation_id).cloned().unwrap_or_default();
        if prev.name_at.is_some_and(|name_at| at < name_at) {
            return;
        }
        if prev.name.as_deref() == Some(label.as_str()) && prev.name_at == Some(at) {
            return;
        }
        let mut next = GroupState {
            name: Some(label),
            name_at: Some(at),
            ..prev
        };
        next.touch("name");
        next.touch("nameAt");
        self.put(conversation_id, next);
    }

    pub fn set_seen(&mut self, conversation_id: &str, members: &[String]) {
        let prev = self.get(conversation_id).cloned().unwrap_or_default();
        // A turn in the group proves we are in it again, whatever we recorded
        // when the admin removed us.
        if prev.seen.as_ref().is_some_and(|s| same_set(s, members)) && !prev.left {
            return;
        }
        let mut next = prev;
        next.left = false;
        next.seen = Some(members.to_vec());
        // `const { left: _left, ...rest } = prev` then `{ ...rest, seen }`:
        // `seen` keeps its slot in `rest` and its value is replaced in place.
        next.drop_field("left");
        next.touch("seen");
        self.put(conversation_id, next);
    }

    /// Record that the admin removed this phantom from the group.
    pub fn mark_left(&mut self, conversation_id: &str) {
        let prev = self.get(conversation_id).cloned().unwrap_or_default();
        if prev.left {
            return;
        }
        let mut next = GroupState { left: true, ..prev };
        next.touch("left");
        self.put(conversation_id, next);
    }

    /// The admin added this phantom back: clear the removal flag.
    pub fn clear_left(&mut self, conversation_id: &str) {
        let prev = self.get(conversation_id).cloned().unwrap_or_default();
        if !prev.left {
            return;
        }
        let mut next = GroupState {
            left: false,
            ..prev
        };
        next.drop_field("left");
        self.put(conversation_id, next);
    }

    /// True when this phantom was removed from the group and has not been back.
    pub fn left(&self, conversation_id: &str) -> bool {
        self.get(conversation_id).is_some_and(|s| s.left)
    }

    fn put(&mut self, conversation_id: &str, state: GroupState) {
        let key = group_state_key(conversation_id).to_string();
        // `Map.delete` then `Map.set`: an existing key moves to the end.
        self.groups.retain(|(k, _)| *k != key);
        self.groups.push((key, state));
        while self.groups.len() > GROUPS_MAX {
            self.groups.remove(0);
        }
        let root = Json::Obj(
            self.groups
                .iter()
                .map(|(k, st)| (k.clone(), state_json(st)))
                .collect(),
        );
        let mut body = String::new();
        write_compact(&root, &mut body);
        body.push('\n');
        let tmp = PathBuf::from(format!(
            "{}.{}.tmp",
            self.path.display(),
            std::process::id()
        ));
        let result = (|| -> std::io::Result<()> {
            // The mode is applied at creation, like `writeFileSync(..., {mode:
            // 0o600})`: the group ids, member hexes and names are never
            // readable through a looser temp file, not even briefly.
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)?;
                file.write_all(body.as_bytes())?;
            }
            #[cfg(not(unix))]
            {
                fs::write(&tmp, body.as_bytes())?;
            }
            fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if let Err(e) = result {
            log::warn(
                "phantomchat: group state not saved",
                &[("error", json!(e.to_string()))],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn group_state_key_strips_the_phantomchat_prefix_only() {
        assert_eq!(group_state_key("phantomchat:group:g1"), "group:g1");
        assert_eq!(group_state_key("group:g1"), "group:g1");
        assert_eq!(group_state_key("phantomchat:"), "");
    }

    #[test]
    fn state_round_trips_through_the_file_and_normalises_keys() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = GroupStateStore::new(dir.path());
            store.set_name("phantomchat:group:g1", "Ops", 1_700_000_000.0);
            store.set_roster("group:g1", &ids(&["aa", "bb"]), Some(1_700_000_100.0));
            store.set_kind("phantomchat:group:g1", GroupKind::Session);
            store.set_seen("group:g1", &ids(&["aa"]));
            assert_eq!(store.count_turn("phantomchat:group:g1"), 1);
            assert_eq!(store.count_turn("group:g1"), 2);
            store.set_nudged_name("phantomchat:group:g1", "Ops");
            assert!(store.apply_removal("group:g1", "BB", 1_700_000_200.0));
        }
        // Reopen: the persona-facing and raw keys resolved to one entry.
        let store = GroupStateStore::new(dir.path());
        assert_eq!(store.name("group:g1"), Some("Ops"));
        assert_eq!(store.roster("group:g1"), Some(&ids(&["aa"])[..]));
        assert_eq!(
            store.roster("phantomchat:group:g1"),
            Some(&ids(&["aa"])[..])
        );
        assert_eq!(
            store.roster_at("phantomchat:group:g1"),
            Some(1_700_000_100.0)
        );
        assert_eq!(store.kind("phantomchat:group:g1"), Some(GroupKind::Session));
        assert_eq!(store.seen("group:g1"), Some(&ids(&["aa"])[..]));
        assert_eq!(store.nudged_name("group:g1"), Some("Ops"));
        assert_eq!(
            store.removals("group:g1"),
            Some(&[("bb".to_string(), 1_700_000_200.0)][..])
        );
        assert!(!store.left("group:g1"));
    }

    #[test]
    fn file_is_compact_jsons_and_written_0600() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_name("group:g1", "Ops", 1_700_000_000.0);
        let text = fs::read_to_string(dir.path().join(GROUP_STATE_FILE)).unwrap();
        assert_eq!(
            text,
            "{\"group:g1\":{\"name\":\"Ops\",\"nameAt\":1700000000}}\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(GROUP_STATE_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn persisted_field_order_follows_the_js_object_insertion_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_name("group:g1", "Ops", 1_700_000_000.0);
        store.set_roster("group:g1", &ids(&["aa", "bb"]), Some(1_700_000_100.0));
        store.set_kind("group:g1", GroupKind::Session);
        store.set_seen("group:g1", &ids(&["aa"]));
        store.count_turn("group:g1");
        store.count_turn("group:g1");
        store.set_nudged_name("group:g1", "Ops");
        assert!(store.apply_removal("group:g1", "bb", 1_700_000_200.0));
        // The exact bytes the TS store writes for the same call sequence.
        let text = fs::read_to_string(dir.path().join(GROUP_STATE_FILE)).unwrap();
        assert_eq!(
            text,
            concat!(
                "{\"group:g1\":{\"name\":\"Ops\",\"nameAt\":1700000000,",
                "\"roster\":[\"aa\"],\"rosterAt\":1700000100,\"kind\":\"session\",",
                "\"seen\":[\"aa\"],\"turns\":2,\"nudgedName\":\"Ops\",",
                "\"removedAt\":{\"bb\":1700000200}}}\n"
            )
        );
    }

    #[test]
    fn set_seen_replaces_an_existing_seen_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_name("group:g1", "Ops", 1_700_000_000.0);
        store.set_seen("group:g1", &ids(&["aa"]));
        store.set_kind("group:g1", GroupKind::Group);
        store.set_seen("group:g1", &ids(&["aa", "bb"]));
        let text = fs::read_to_string(dir.path().join(GROUP_STATE_FILE)).unwrap();
        assert_eq!(
            text,
            concat!(
                "{\"group:g1\":{\"name\":\"Ops\",\"nameAt\":1700000000,",
                "\"seen\":[\"aa\",\"bb\"],\"kind\":\"group\"}}\n"
            )
        );
        // Same when `left` was the only field dropped: `seen` still keeps the
        // slot it had before the removal.
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_seen("group:g1", &ids(&["aa"]));
        store.set_kind("group:g1", GroupKind::Group);
        store.mark_left("group:g1");
        store.set_seen("group:g1", &ids(&["aa", "bb"]));
        let text = fs::read_to_string(dir.path().join(GROUP_STATE_FILE)).unwrap();
        assert_eq!(
            text,
            concat!(
                "{\"group:g1\":{\"seen\":[\"aa\",\"bb\"],",
                "\"kind\":\"group\"}}\n"
            )
        );
    }

    #[test]
    fn reinserted_fields_move_to_the_end_like_a_js_object() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_kind("group:g1", GroupKind::Group);
        store.set_roster("group:g1", &ids(&["aa"]), Some(1_700_000_100.0));
        store.mark_left("group:g1");
        // setSeen drops `left` (destructuring delete); `seen` was absent, so
        // it lands last.
        store.set_seen("group:g1", &ids(&["aa", "bb"]));
        let text = fs::read_to_string(dir.path().join(GROUP_STATE_FILE)).unwrap();
        assert_eq!(
            text,
            concat!(
                "{\"group:g1\":{\"kind\":\"group\",\"roster\":[\"aa\"],",
                "\"rosterAt\":1700000100,\"seen\":[\"aa\",\"bb\"]}}\n"
            )
        );
        // An unstamped setRoster drops rosterAt and moves roster last.
        store.set_roster("group:g1", &ids(&["cc"]), None);
        let text = fs::read_to_string(dir.path().join(GROUP_STATE_FILE)).unwrap();
        assert_eq!(
            text,
            concat!(
                "{\"group:g1\":{\"kind\":\"group\",\"roster\":[\"cc\"],",
                "\"seen\":[\"aa\",\"bb\"]}}\n"
            )
        );
        // markLeft re-appends `left` at the end.
        store.mark_left("group:g1");
        let text = fs::read_to_string(dir.path().join(GROUP_STATE_FILE)).unwrap();
        assert_eq!(
            text,
            concat!(
                "{\"group:g1\":{\"kind\":\"group\",\"roster\":[\"cc\"],",
                "\"seen\":[\"aa\",\"bb\"],\"left\":true}}\n"
            )
        );
    }

    #[test]
    fn unreadable_file_starts_empty_and_survives() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(GROUP_STATE_FILE), "not json").unwrap();
        let store = GroupStateStore::new(dir.path());
        assert_eq!(store.name("group:g1"), None);
        assert_eq!(store.roster("group:g1"), None);
    }

    #[test]
    fn load_skips_bad_fields_and_non_objects() {
        let dir = tempfile::tempdir().unwrap();
        // `name` without a finite `nameAt` is dropped; a non-string entry is
        // not an object; `turns` must be a positive integer; `left` must be
        // exactly true.
        fs::write(
            dir.path().join(GROUP_STATE_FILE),
            r#"{"group:a":{"name":"Ops","nameAt":"nope","seen":["aa",2],"turns":2.5,"left":1},
                "group:b":"nope",
                "group:c":{"name":"Ops","nameAt":5,"turns":3,"left":true,"kind":"bogus"}}"#,
        )
        .unwrap();
        let store = GroupStateStore::new(dir.path());
        assert_eq!(store.name("group:a"), None);
        assert_eq!(store.seen("group:a"), Some(&ids(&["aa"])[..]));
        assert_eq!(store.roster_at("group:a"), None);
        assert_eq!(store.name("group:b"), None);
        assert!(!store.left("group:b"));
        assert_eq!(store.name("group:c"), Some("Ops"));
        assert_eq!(store.seen("group:c"), None);
        let turns = store.get("group:c").unwrap().turns;
        assert_eq!(turns, Some(3));
        assert!(store.left("group:c"));
        assert_eq!(store.kind("group:c"), None);
    }

    #[test]
    fn names_are_sanitised_capped_and_ordered_by_event_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_name("group:g", "  [ops]\tteam  ", 100.0);
        assert_eq!(store.name("group:g"), Some("\u{FF3B}ops\u{FF3D} team"));
        // An older event never wins.
        store.set_name("group:g", "Older", 50.0);
        assert_eq!(store.name("group:g"), Some("\u{FF3B}ops\u{FF3D} team"));
        // Same event time with a new name wins.
        store.set_name("group:g", "Newer", 100.0);
        assert_eq!(store.name("group:g"), Some("Newer"));
        // Empty labels are refused; long names are capped by code point.
        store.set_name("group:g", "   ", 200.0);
        assert_eq!(store.name("group:g"), Some("Newer"));
        let long = "😀".repeat(81);
        store.set_name("group:g", &long, 300.0);
        assert_eq!(
            store.name("group:g").unwrap().chars().count(),
            GROUP_NAME_MAX + 1
        );
        assert!(store.name("group:g").unwrap().ends_with('\u{2026}'));
    }

    #[test]
    fn apply_removal_respects_prior_list_and_removal_times() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_roster("group:g", &ids(&["aa", "bb"]), Some(100.0));
        // A removal older than the full list is superseded by it.
        assert!(!store.apply_removal("group:g", "aa", 90.0));
        assert_eq!(store.roster("group:g"), Some(&ids(&["aa", "bb"])[..]));
        // A post-list removal wins and drops the member.
        assert!(store.apply_removal("group:g", "AA", 110.0));
        assert_eq!(store.roster("group:g"), Some(&ids(&["bb"])[..]));
        // The same removal again (or an older one for that member) is a no-op.
        assert!(!store.apply_removal("group:g", "aa", 110.0));
        assert!(!store.apply_removal("group:g", "aa", 105.0));
        // Removing somebody not on the list keeps the time but changes nothing.
        assert!(!store.apply_removal("group:g", "cc", 120.0));
        assert_eq!(
            store.removals("group:g"),
            Some(&[("aa".to_string(), 110.0), ("cc".to_string(), 120.0)][..])
        );
    }

    #[test]
    fn apply_removal_on_a_legacy_snapshot_promotes_seen_to_roster() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_seen("group:g", &ids(&["aa", "bb"]));
        assert!(store.apply_removal("group:g", "aa", 5.0));
        assert_eq!(store.roster("group:g"), Some(&ids(&["bb"])[..]));
        // A legacy snapshot without the member still becomes a roster.
        let mut store2 = GroupStateStore::new(dir.path());
        store2.set_seen("group:g2", &ids(&["bb"]));
        assert!(store2.apply_removal("group:g2", "aa", 5.0));
        assert_eq!(store2.roster("group:g2"), Some(&ids(&["bb"])[..]));
    }

    #[test]
    fn apply_removal_without_prev_or_roster_or_seen_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        assert!(!store.apply_removal("group:none", "aa", 1.0));
        store.set_kind("group:g", GroupKind::Group);
        assert!(!store.apply_removal("group:g", "aa", 1.0));
        assert_eq!(store.removals("group:g"), None);
    }

    #[test]
    fn set_roster_drops_superseded_removals_and_clears_unstamped() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_roster("group:g", &ids(&["aa", "bb"]), Some(100.0));
        assert!(store.apply_removal("group:g", "aa", 110.0));
        assert_eq!(store.removals("group:g").map(|r| r.len()), Some(1));
        // A newer full list supersedes the removal.
        store.set_roster("group:g", &ids(&["aa", "bb", "cc"]), Some(120.0));
        assert_eq!(store.removals("group:g"), None);
        assert_eq!(store.roster("group:g"), Some(&ids(&["aa", "bb", "cc"])[..]));
        assert_eq!(store.roster_at("group:g"), Some(120.0));
        // An unstamped list clears the stamp.
        store.set_roster("group:g", &ids(&["aa"]), None);
        assert_eq!(store.roster_at("group:g"), None);
        assert_eq!(store.roster("group:g"), Some(&ids(&["aa"])[..]));
    }

    #[test]
    fn left_flag_and_seen_turn() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.set_seen("group:g", &ids(&["aa"]));
        store.mark_left("group:g");
        assert!(store.left("group:g"));
        // A turn in the group proves we are back.
        store.set_seen("group:g", &ids(&["aa"]));
        assert!(!store.left("group:g"));
        store.mark_left("group:g");
        store.clear_left("group:g");
        assert!(!store.left("group:g"));
    }

    #[test]
    fn missing_agent_dir_fails_to_save_but_keeps_state_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let mut store = GroupStateStore::new(&missing);
        store.set_nudged_name("group:g", "Ops");
        assert_eq!(store.nudged_name("group:g"), Some("Ops"));
        assert!(!missing.join(GROUP_STATE_FILE).exists());
    }

    #[test]
    fn record_group_name_stores_name_and_class_by_control_time() {
        let dir = tempfile::tempdir().unwrap();
        record_group_name(
            dir.path(),
            "g1",
            "Ops",
            1_700_000_000.0,
            Some(GroupKind::Session),
        );
        {
            let store = GroupStateStore::new(dir.path());
            assert_eq!(store.name("group:g1"), Some("Ops"));
            assert_eq!(store.kind("group:g1"), Some(GroupKind::Session));
        }
        // An older control never overrides a newer name; the class has no
        // ordering (TS `noteGroupName` calls `setKind` whenever a create states
        // one), so a late create does state it, and a control with no class
        // leaves it alone.
        record_group_name(
            dir.path(),
            "g1",
            "Old",
            1_600_000_000.0,
            Some(GroupKind::Group),
        );
        {
            let store = GroupStateStore::new(dir.path());
            assert_eq!(store.name("group:g1"), Some("Ops"));
            assert_eq!(store.kind("group:g1"), Some(GroupKind::Group));
        }
        record_group_name(dir.path(), "g1", "Ops 2", 1_700_000_100.0, None);
        let store = GroupStateStore::new(dir.path());
        assert_eq!(store.name("group:g1"), Some("Ops 2"));
        assert_eq!(store.kind("group:g1"), Some(GroupKind::Group));
    }

    #[test]
    fn a_rewrite_keeps_the_deleted_at_group_control_wrote() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(GROUP_STATE_FILE),
            r#"{"group:g1":{"seen":["aa"],"roster":["aa"],"left":true,"deletedAt":1700000000000}}"#,
        )
        .unwrap();
        let mut store = GroupStateStore::new(dir.path());
        store.clear_left("group:g1");
        let text = fs::read_to_string(dir.path().join(GROUP_STATE_FILE)).unwrap();
        assert!(text.contains("\"deletedAt\":1700000000000"), "{text}");
        assert!(!text.contains("\"left\""), "{text}");
    }

    #[test]
    fn remembers_at_most_five_hundred_groups_dropping_the_oldest_touch() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = GroupStateStore::new(dir.path());
        for i in 0..GROUPS_MAX {
            store.set_nudged_name(&format!("group:{i}"), "x");
        }
        // Touching 0 moves it to the end, so 1 becomes the oldest.
        store.set_kind("group:0", GroupKind::Group);
        store.set_nudged_name(&format!("group:{}", GROUPS_MAX), "x");
        assert!(!store.left(&format!("group:{}", GROUPS_MAX)));
        assert!(store.get("group:1").is_none());
        assert!(store.get("group:0").is_some());
        assert!(store.get(&format!("group:{}", GROUPS_MAX)).is_some());
        let reopened = GroupStateStore::new(dir.path());
        assert!(reopened.get("group:1").is_none());
        assert!(reopened.get("group:0").is_some());
    }
}
