//! The host method allowlists. The shell refuses anything else before it
//! reaches the sidecar, and the sidecar refuses it again (app/host/methods.ts
//! and app/host/services.ts). A test keeps the three lists identical.

/// Engine methods: `window.phantomchatDesktop.phantombot.call`.
pub const PHANTOMBOT_METHODS: &[&str] = &[
    "info",
    "personas.list",
    "personas.exists",
    "personas.create",
    "personas.delete",
    "providers.list",
    "providers.check",
    "harnesses.detect",
    "voiceModels.providers",
    "voiceModels.check",
    "decisionModels.check",
    "embeddings.providers",
    "embeddings.check",
    "platformModels.supported",
    "platformModels.check",
    "persona.configure",
    "persona.brain",
    "persona.brainCheck",
    "persona.platformModels",
    "persona.secrets.set",
    "persona.secrets.has",
    "persona.secrets.delete",
    "persona.memory.search",
    "persona.memory.capture",
    "persona.memory.refresh",
    "persona.turn",
    "persona.askJson",
    "persona.decide",
    "turn.cancel",
    "persona.phantomchat.info",
    "persona.phantomchat.allow",
    "persona.phantomchat.disallow",
    "persona.phantomchat.start",
    "persona.phantomchat.stop",
    "persona.phantomchat.status",
    "tools.run",
    "tools.cancel",
];

/// Desktop services the sidecar runs for the other page APIs.
pub const DESKTOP_METHODS: &[&str] = &[
    "desktop.decisionModel.get",
    "desktop.decisionModel.check",
    "desktop.decisionModel.save",
    "desktop.embeddings.get",
    "desktop.embeddings.providers",
    "desktop.embeddings.check",
    "desktop.embeddings.save",
    "desktop.voiceModels",
    "desktop.localPersonas.list",
    "desktop.localPersonas.allow",
    "desktop.localTools.setOwner",
    "desktop.localTools.enabled",
    "desktop.localTools.set",
    "desktop.localTools.message",
];

/// Largest request forwarded, as serialized JSON (same as the Electron bridge).
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

pub fn is_phantombot_method(method: &str) -> bool {
    PHANTOMBOT_METHODS.contains(&method)
}

pub fn is_desktop_method(method: &str) -> bool {
    DESKTOP_METHODS.contains(&method)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The quoted strings of the first `[ ... ] as const` array after `marker`.
    fn ts_list(source: &str, marker: &str) -> Vec<String> {
        let start = source.find(marker).expect("marker") + marker.len();
        let body = &source[start..];
        let end = body.find("] as const").expect("end of list");
        body[..end]
            .split('\'')
            .enumerate()
            .filter(|(i, _)| i % 2 == 1)
            .map(|(_, s)| s.to_string())
            .collect()
    }

    #[test]
    fn engine_methods_match_the_sidecar() {
        let ts = ts_list(
            include_str!("../../host/methods.ts"),
            "PHANTOMBOT_METHODS = [",
        );
        assert_eq!(ts, PHANTOMBOT_METHODS);
    }

    #[test]
    fn desktop_methods_match_the_sidecar() {
        let ts = ts_list(
            include_str!("../../host/services.ts"),
            "DESKTOP_METHODS = [",
        );
        assert_eq!(ts, DESKTOP_METHODS);
    }

    #[test]
    fn lookups() {
        assert!(is_phantombot_method("persona.turn"));
        assert!(!is_phantombot_method("desktop.embeddings.get"));
        assert!(is_desktop_method("desktop.embeddings.get"));
        assert!(!is_desktop_method("vault.get"));
    }
}
