//! Typed failures of the embeddable engine (`src/engine/errors.ts`).
//!
//! The engine's internals report failure in several shapes (an `error`
//! HarnessChunk, a thrown Error, a `{ ok: false }` decision). An application
//! needs ONE shape it can switch on, so every public failure is an
//! `EngineError` carrying a stable `code`. The codes are part of the public
//! contract: add new ones freely, never repurpose an existing one.

use std::fmt;

use serde_json::{Map, Value};

/// `EngineErrorCode`: the stable, switchable failure codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineErrorCode {
    /// `root` is missing, relative, or otherwise unusable.
    InvalidRoot,
    /// Another engine (in this or another process) already owns this root.
    RootLocked,
    /// The engine was closed; create a new one.
    EngineClosed,
    /// A persona name is invalid, or the persona does not exist.
    PersonaNotFound,
    /// A persona name is taken (create).
    PersonaExists,
    /// A caller-supplied argument is invalid.
    InvalidArgument,
    /// The persona has no usable harness chain, or no decision model.
    NotConfigured,
    /// Every harness in the chain failed; nothing was answered.
    HarnessFailed,
    /// The turn was cancelled by the caller.
    Cancelled,
    /// Structured output never satisfied the schema.
    SchemaInvalid,
    /// The threat screen held an untrusted message, so there is no answer to
    /// return (structured turns only; a plain turn reports `held: true`).
    Held,
    /// The decision model could not produce an answer.
    DecisionUnavailable,
    /// A persona-level write (config, vault) failed.
    WriteFailed,
    /// Anything else. TypeScript throws a plain `Error` here, which the desktop
    /// host reports under this code.
    Internal,
}

impl EngineErrorCode {
    /// The wire string an application sees (`code`).
    pub fn as_str(self) -> &'static str {
        match self {
            EngineErrorCode::InvalidRoot => "invalid_root",
            EngineErrorCode::RootLocked => "root_locked",
            EngineErrorCode::EngineClosed => "engine_closed",
            EngineErrorCode::PersonaNotFound => "persona_not_found",
            EngineErrorCode::PersonaExists => "persona_exists",
            EngineErrorCode::InvalidArgument => "invalid_argument",
            EngineErrorCode::NotConfigured => "not_configured",
            EngineErrorCode::HarnessFailed => "harness_failed",
            EngineErrorCode::Cancelled => "cancelled",
            EngineErrorCode::SchemaInvalid => "schema_invalid",
            EngineErrorCode::Held => "held",
            EngineErrorCode::DecisionUnavailable => "decision_unavailable",
            EngineErrorCode::WriteFailed => "write_failed",
            EngineErrorCode::Internal => "internal",
        }
    }

    /// The code for a wire string; `None` for an unknown one.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "invalid_root" => EngineErrorCode::InvalidRoot,
            "root_locked" => EngineErrorCode::RootLocked,
            "engine_closed" => EngineErrorCode::EngineClosed,
            "persona_not_found" => EngineErrorCode::PersonaNotFound,
            "persona_exists" => EngineErrorCode::PersonaExists,
            "invalid_argument" => EngineErrorCode::InvalidArgument,
            "not_configured" => EngineErrorCode::NotConfigured,
            "harness_failed" => EngineErrorCode::HarnessFailed,
            "cancelled" => EngineErrorCode::Cancelled,
            "schema_invalid" => EngineErrorCode::SchemaInvalid,
            "held" => EngineErrorCode::Held,
            "decision_unavailable" => EngineErrorCode::DecisionUnavailable,
            "write_failed" => EngineErrorCode::WriteFailed,
            "internal" => EngineErrorCode::Internal,
            _ => return None,
        })
    }
}

/// `EngineError`: `code`, `message` and optional machine-readable `details`
/// (never a secret value). `name` is `EngineError` in TypeScript.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineError {
    pub code: EngineErrorCode,
    pub message: String,
    pub details: Option<Map<String, Value>>,
}

impl EngineError {
    pub fn new(code: EngineErrorCode, message: impl Into<String>) -> Self {
        EngineError {
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(
        code: EngineErrorCode,
        message: impl Into<String>,
        details: Map<String, Value>,
    ) -> Self {
        EngineError {
            code,
            message: message.into(),
            details: Some(details),
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EngineError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip_through_their_wire_strings() {
        let all = [
            (EngineErrorCode::InvalidRoot, "invalid_root"),
            (EngineErrorCode::RootLocked, "root_locked"),
            (EngineErrorCode::EngineClosed, "engine_closed"),
            (EngineErrorCode::PersonaNotFound, "persona_not_found"),
            (EngineErrorCode::PersonaExists, "persona_exists"),
            (EngineErrorCode::InvalidArgument, "invalid_argument"),
            (EngineErrorCode::NotConfigured, "not_configured"),
            (EngineErrorCode::HarnessFailed, "harness_failed"),
            (EngineErrorCode::Cancelled, "cancelled"),
            (EngineErrorCode::SchemaInvalid, "schema_invalid"),
            (EngineErrorCode::Held, "held"),
            (EngineErrorCode::DecisionUnavailable, "decision_unavailable"),
            (EngineErrorCode::WriteFailed, "write_failed"),
            (EngineErrorCode::Internal, "internal"),
        ];
        for (code, wire) in all {
            assert_eq!(code.as_str(), wire);
            assert_eq!(EngineErrorCode::parse(wire), Some(code));
        }
        assert_eq!(EngineErrorCode::parse("not_a_code"), None);
    }

    #[test]
    fn details_are_optional_and_display_is_the_message() {
        let plain = EngineError::new(EngineErrorCode::InvalidArgument, "bad input");
        assert_eq!(plain.details, None);
        assert_eq!(plain.to_string(), "bad input");
        let mut details = Map::new();
        details.insert("provider".into(), Value::String("x".into()));
        let with = EngineError::with_details(
            EngineErrorCode::InvalidArgument,
            "bad provider",
            details.clone(),
        );
        assert_eq!(with.details, Some(details));
        assert_eq!(with.code, EngineErrorCode::InvalidArgument);
    }
}
