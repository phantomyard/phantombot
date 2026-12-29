//! Where a phantom gets its decision model, embeddings and voice from: the
//! app's shared setting, or its own.
//!
//! A phantom of this app follows the shared setting until it is given its own.
//! A phantom of the phantombot installed on this PC is the other way round: it
//! came with its own models, so it follows the app only for a slot the
//! principal put on the app's setting. `model-sources.json` holds only those
//! exceptions, never a key.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{lock, read_json, write_settings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    DecisionModel,
    Embeddings,
    Voice,
}

pub const SLOTS: [Slot; 3] = [Slot::DecisionModel, Slot::Embeddings, Slot::Voice];

impl Slot {
    /// Its name in a phantom's settings.
    pub fn id(self) -> &'static str {
        match self {
            Slot::DecisionModel => "decisionModel",
            Slot::Embeddings => "embeddings",
            Slot::Voice => "voice",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct State {
    /// The app's phantoms with their own setting for a slot.
    own: BTreeMap<String, BTreeSet<String>>,
    /// The installed phantombot's phantoms that follow the app for a slot, and
    /// the Voice ID picked for one that follows its voice.
    following: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Default)]
pub struct ModelSources {
    /// `None` keeps the choices in memory only (tests).
    file: Option<PathBuf>,
    state: Mutex<State>,
}

impl ModelSources {
    pub fn open(file: PathBuf) -> Self {
        let state = read_json(&file).and_then(|raw| serde_json::from_value(raw).ok());
        Self {
            file: Some(file),
            state: Mutex::new(state.unwrap_or_default()),
        }
    }

    /// Changes the choices, on disk first: one that is not stored is not made.
    fn change(&self, edit: impl FnOnce(&mut State)) -> io::Result<()> {
        let mut state = lock(&self.state);
        let mut next = state.clone();
        edit(&mut next);
        next.own.retain(|_, slots| !slots.is_empty());
        next.following.retain(|_, slots| !slots.is_empty());
        if let Some(file) = &self.file {
            write_settings(file, &next)?;
        }
        *state = next;
        Ok(())
    }

    /// Whether this app's phantom has its own setting for `slot`.
    pub fn owns(&self, persona: &str, slot: Slot) -> bool {
        let state = lock(&self.state);
        state
            .own
            .get(persona)
            .is_some_and(|slots| slots.contains(slot.id()))
    }

    /// Whether any of this app's phantoms has its own setting for `slot`.
    pub fn any_own(&self, slot: Slot) -> bool {
        let state = lock(&self.state);
        state.own.values().any(|slots| slots.contains(slot.id()))
    }

    pub fn set_own(&self, persona: &str, slot: Slot, own: bool) -> io::Result<()> {
        if self.owns(persona, slot) == own {
            return Ok(());
        }
        self.change(|state| {
            let slots = state.own.entry(persona.to_owned()).or_default();
            if own {
                slots.insert(slot.id().into());
            } else {
                slots.remove(slot.id());
            }
        })
    }

    /// Nothing is left of a phantom that was deleted, or whose server decides.
    pub fn forget(&self, persona: &str) -> io::Result<()> {
        if !lock(&self.state).own.contains_key(persona) {
            return Ok(());
        }
        self.change(|state| drop(state.own.remove(persona)))
    }

    /// The Voice ID (or `""`) of an installed phantom that follows the app.
    pub fn follows(&self, persona: &str, slot: Slot) -> Option<String> {
        let state = lock(&self.state);
        state.following.get(persona)?.get(slot.id()).cloned()
    }

    pub fn set_follows(&self, persona: &str, slot: Slot, voice: Option<&str>) -> io::Result<()> {
        if self.follows(persona, slot).as_deref() == voice {
            return Ok(());
        }
        self.change(|state| {
            let slots = state.following.entry(persona.to_owned()).or_default();
            match voice {
                Some(voice) => drop(slots.insert(slot.id().into(), voice.into())),
                None => drop(slots.remove(slot.id())),
            }
        })
    }

    /// Every installed phantom that follows the app for `slot`.
    pub fn followers(&self, slot: Slot) -> Vec<(String, String)> {
        let state = lock(&self.state);
        let voice = |(name, slots): (&String, &BTreeMap<String, String>)| {
            Some((name.clone(), slots.get(slot.id())?.clone()))
        };
        state.following.iter().filter_map(voice).collect()
    }

    /// `{decisionModel, embeddings, voice}`: `"app"` or `"own"`.
    pub fn of(&self, persona: &str, host: bool) -> Value {
        let mut out = json!({});
        for slot in SLOTS {
            let app = if host {
                self.follows(persona, slot).is_some()
            } else {
                !self.owns(persona, slot)
            };
            out[slot.id()] = json!(if app { "app" } else { "own" });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exceptions_are_kept_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("model-sources.json");
        let sources = ModelSources::open(file.clone());
        let all =
            |source: &str| json!({"decisionModel": source, "embeddings": source, "voice": source});
        assert_eq!(sources.of("ana", false), all("app"));
        assert_eq!(sources.of("max", true), all("own"));

        sources.set_own("ana", Slot::Embeddings, true).unwrap();
        sources
            .set_follows("max", Slot::Voice, Some("nova"))
            .unwrap();
        let sources = ModelSources::open(file.clone());
        assert_eq!(sources.of("ana", false)["embeddings"], "own");
        assert_eq!(sources.of("max", true)["voice"], "app");
        assert_eq!(
            sources.followers(Slot::Voice),
            [("max".into(), "nova".into())]
        );
        // The app's `max` is not the installed one.
        assert_eq!(sources.of("max", false), all("app"));

        sources.forget("ana").unwrap();
        sources.set_follows("max", Slot::Voice, None).unwrap();
        assert_eq!(
            read_json(&file).unwrap(),
            json!({"own": {}, "following": {}})
        );
    }
}
