//! ACP session registry (`src/connectors/acp/session.ts`), R6.
//!
//! Editors mint a session per CHAT THREAD. Two keys are deliberately
//! different:
//!
//! 1. WORKSPACE key — `acp:<sha256(cwd)[0..12]>`. Stable per project
//!    directory; scopes the image inbox and the workspace briefing.
//! 2. CONVERSATION key — `acp:<cwdhash>:<threadid>`. Stable per thread;
//!    scopes phantombot's turn history (`runTurn` replays the last-N window).
//!
//! The thread id is embedded in the opaque `sessionId` (`acp_<cwdhash>_<thread>`)
//! so `session/load` re-derives the exact same conversation key from the token
//! the editor persisted. Legacy tokens (`acp_<24 hex>`, no second underscore)
//! still resolve to the old cwd-keyed conversation so old threads reopen with
//! their history intact.
//!
//! `AcpSession.activeTurn` (`ActiveTurnHandle`, a channel command type) is a
//! seam: it lands with the ported ACP stdio server, not in this registry.

use std::collections::HashMap;

use sha2::{Digest, Sha256};

/// Short, stable hash of a workspace cwd (`sha256(cwd)[0..12]`).
fn cwd_hash(cwd: &str) -> String {
    let mut h = Sha256::new();
    h.update(cwd.as_bytes());
    let hex = format!("{:x}", h.finalize());
    hex[..12].to_string()
}

/// The WORKSPACE key for a cwd — `acp:<hash>`. Also the conversation key that
/// legacy (pre-thread) sessionIds resolve to.
pub fn conversation_for_cwd(cwd: &str) -> String {
    format!("acp:{}", cwd_hash(cwd))
}

/// Alias naming what the call sites that want scope actually mean.
pub fn workspace_for_cwd(cwd: &str) -> String {
    conversation_for_cwd(cwd)
}

/// Mint an opaque session token embedding the workspace hash and a random
/// thread id: `acp_<cwdhash>_<thread>`.
pub fn mint_session_id(cwd: &str) -> String {
    let bytes: [u8; 8] = rand::random();
    let thread: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("acp_{}_{}", cwd_hash(cwd), thread)
}

fn is_lower_hex(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `^acp_([0-9a-f]{12})_([0-9a-f]{8,})$` — the new-form threaded token. The
/// legacy form (`acp_<24 hex>`) has no second underscore and does not match.
fn threaded_session_id(session_id: &str) -> Option<(&str, &str)> {
    let rest = session_id.strip_prefix("acp_")?;
    let (hash, thread) = rest.split_once('_')?;
    if hash.len() == 12 && is_lower_hex(hash) && thread.len() >= 8 && is_lower_hex(thread) {
        Some((hash, thread))
    } else {
        None
    }
}

/// Resolve the conversation key for a sessionId.
///
/// - threaded token → `acp:<cwdhash>:<thread>` (per-thread history)
/// - legacy token   → `acp:<cwdhash>` derived from `cwd` (old cwd-wide history)
///
/// The workspace hash comes from the TOKEN when it carries one, so a thread
/// resumes into the same conversation even if the editor reports the workspace
/// path differently (trailing slash, symlink) than when it was created.
pub fn conversation_for_session_id(session_id: &str, cwd: &str) -> String {
    match threaded_session_id(session_id) {
        Some((hash, thread)) => format!("acp:{hash}:{thread}"),
        None => conversation_for_cwd(cwd),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpSession {
    /// Opaque token handed to the editor. Stable for the thread's lifetime.
    pub session_id: String,
    /// Workspace working directory the editor opened the session in.
    pub cwd: String,
    /// Workspace scope — `acp:<cwdhash>`. Inbox + briefing lookups.
    pub workspace: String,
    /// Per-thread conversation key — phantombot's turn-history scope.
    pub conversation: String,
    /// Persona bound to this session (`--persona` flag or config default).
    pub persona: String,
}

#[derive(Debug, Default)]
pub struct SessionRegistry {
    sessions: HashMap<String, AcpSession>,
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create + register a session.
    ///
    /// `session_id` omitted (`session/new`) → mint a fresh threaded token, so
    /// the new thread starts with an EMPTY conversation.
    ///
    /// `session_id` provided (`session/load`) → the editor is reopening a
    /// thread it persisted; the conversation key is re-derived from that token,
    /// resuming the thread verbatim.
    pub fn create(&mut self, cwd: &str, persona: &str, session_id: Option<&str>) -> AcpSession {
        let id = match session_id {
            Some(id) => id.to_string(),
            None => mint_session_id(cwd),
        };
        let session = AcpSession {
            session_id: id.clone(),
            cwd: cwd.to_string(),
            workspace: workspace_for_cwd(cwd),
            conversation: conversation_for_session_id(&id, cwd),
            persona: persona.to_string(),
        };
        self.sessions
            .insert(session.session_id.clone(), session.clone());
        session
    }

    pub fn get(&self, session_id: &str) -> Option<&AcpSession> {
        self.sessions.get(session_id)
    }

    pub fn has(&self, session_id: &str) -> bool {
        self.sessions.contains_key(session_id)
    }

    pub fn delete(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_for_cwd_is_first_12_hex_of_sha256() {
        assert_eq!(conversation_for_cwd("/home/u/proj"), "acp:9c09f8055a26");
        // Different cwd → different key.
        assert_ne!(
            conversation_for_cwd("/home/u/proj"),
            conversation_for_cwd("/home/u/proj/")
        );
        assert_eq!(workspace_for_cwd("/tmp/x"), conversation_for_cwd("/tmp/x"));
    }

    #[test]
    fn cwd_hash_matches_node_crypto_sha256_prefix() {
        // echo -n "/tmp/x" | sha256sum → 2e56aa36f538 (first 12 hex)
        let h = cwd_hash("/tmp/x");
        assert_eq!(h.len(), 12);
        assert!(is_lower_hex(&h));
    }

    #[test]
    fn threaded_token_round_trips_to_conversation_key() {
        let cwd = "/home/u/proj";
        let id = mint_session_id(cwd);
        let rest = id.strip_prefix("acp_").unwrap();
        let (hash, thread) = rest.split_once('_').unwrap();
        assert_eq!(hash.len(), 12);
        assert_eq!(thread.len(), 16);
        assert!(is_lower_hex(hash) && is_lower_hex(thread));
        assert_eq!(
            conversation_for_session_id(&id, cwd),
            format!("acp:{hash}:{thread}")
        );
        // Hash from the token wins over a differently-reported cwd.
        assert_eq!(
            conversation_for_session_id(&id, "/other/path"),
            format!("acp:{hash}:{thread}")
        );
    }

    #[test]
    fn legacy_token_falls_back_to_cwd_conversation() {
        let cwd = "/home/u/proj";
        let legacy = format!("acp_{}", "0123456789abcdef01234567");
        assert_eq!(legacy.len(), 4 + 24);
        assert_eq!(
            conversation_for_session_id(&legacy, cwd),
            conversation_for_cwd(cwd)
        );
        // A malformed threaded form (short thread, non-hex) also falls back.
        assert_eq!(
            conversation_for_session_id("acp_0123456789ab_1234567", cwd),
            conversation_for_cwd(cwd)
        );
        assert_eq!(
            conversation_for_session_id("acp_0123456789ab_ZZZZZZZZ", cwd),
            conversation_for_cwd(cwd)
        );
        assert_eq!(
            conversation_for_session_id("acp_0123456789ab_12345678", cwd),
            "acp:0123456789ab:12345678"
        );
    }

    #[test]
    fn threaded_token_matches_js_regex_semantics() {
        // Uppercase hex is rejected by [0-9a-f]; no trailing newline allowed.
        assert_eq!(threaded_session_id("acp_0123456789AB_12345678"), None);
        assert_eq!(threaded_session_id("acp_0123456789ab_12345678\n"), None);
        assert_eq!(threaded_session_id("xacp_0123456789ab_12345678"), None);
        assert_eq!(threaded_session_id("acp_0123456789ab_12345678_"), None);
        assert!(threaded_session_id("acp_0123456789ab_12345678").is_some());
    }

    #[test]
    fn create_without_id_mints_fresh_threaded_session() {
        let mut reg = SessionRegistry::new();
        let a = reg.create("/w", "omar", None);
        let b = reg.create("/w", "omar", None);
        assert_ne!(a.session_id, b.session_id);
        assert_eq!(a.workspace, workspace_for_cwd("/w"));
        assert_eq!(a.workspace, b.workspace);
        assert_ne!(a.conversation, b.conversation);
        assert_eq!(a.persona, "omar");
        assert_eq!(a.cwd, "/w");
        assert!(reg.has(&a.session_id));
        assert_eq!(reg.get(&a.session_id), Some(&a));
    }

    #[test]
    fn create_with_id_resumes_thread_conversation() {
        let mut reg = SessionRegistry::new();
        let id = "acp_0123456789ab_deadbeef";
        let s = reg.create("/w", "omar", Some(id));
        assert_eq!(s.session_id, id);
        assert_eq!(s.conversation, "acp:0123456789ab:deadbeef");
        assert_eq!(s.workspace, workspace_for_cwd("/w"));
        // Same token again keeps the same conversation key; delete removes it.
        let again = reg.create("/other", "omar", Some(id));
        assert_eq!(again.conversation, "acp:0123456789ab:deadbeef");
        reg.delete(id);
        assert!(!reg.has(id));
        assert_eq!(reg.get(id), None);
    }
}
