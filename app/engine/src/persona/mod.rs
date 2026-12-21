//! Persona files (src/persona/loader.ts `loadPersona`), ported for R1 so the
//! turn engine (R3) can build the system prompt natively (#861).

use std::io;
use std::path::Path;

pub mod prompt;

const SOUL_FILE: &str = "SOUL.md";
const FACTS_FILES: &[&str] = &["BOOT.md", "IDENTITY.md"];
const MEMORY_FILES: &[&str] = &["MEMORY.md"];
const TOOLS_FILES: &[&str] = &["tools.md", "AGENTS.md"];

/// `PersonaFiles`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PersonaFiles {
    /// Facts file (BOOT.md / IDENTITY.md) then SOUL.md, joined by a blank line.
    pub boot: String,
    pub memory: Option<String>,
    pub tools: Option<String>,
    /// mcp.json server ids, sorted; None when there are none.
    pub mcp_servers: Option<Vec<String>>,
    /// phantomchat.json lists at least one allowed npub.
    pub phantomchat_principal: bool,
    pub identity_source: String,
    pub memory_source: Option<String>,
    pub tools_source: Option<String>,
}

#[derive(Debug)]
pub enum LoadError {
    /// `PersonaNotFoundError`: no SOUL.md, BOOT.md or IDENTITY.md.
    NotFound,
    Io(io::Error),
}

fn try_read_first(dir: &Path, names: &[&str]) -> Result<Option<(String, String)>, LoadError> {
    for name in names {
        match std::fs::read(dir.join(name)) {
            // readFile(…, "utf8") replaces invalid sequences rather than failing.
            Ok(b) => {
                return Ok(Some((
                    String::from_utf8_lossy(&b).into_owned(),
                    (*name).to_string(),
                )))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(LoadError::Io(e)),
        }
    }
    Ok(None)
}

/// `loadPersona(agentDir)`.
pub fn load(agent_dir: &Path) -> Result<PersonaFiles, LoadError> {
    let facts = try_read_first(agent_dir, FACTS_FILES)?;
    let soul = try_read_first(agent_dir, &[SOUL_FILE])?;
    if facts.is_none() && soul.is_none() {
        return Err(LoadError::NotFound);
    }
    let parts: Vec<&(String, String)> = [facts.as_ref(), soul.as_ref()]
        .into_iter()
        .flatten()
        .collect();
    let boot = parts
        .iter()
        .map(|p| p.0.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let identity_source = parts
        .iter()
        .map(|p| p.1.as_str())
        .collect::<Vec<_>>()
        .join("+");
    let memory = try_read_first(agent_dir, MEMORY_FILES)?;
    let tools = try_read_first(agent_dir, TOOLS_FILES)?;
    Ok(PersonaFiles {
        boot,
        identity_source,
        memory_source: memory.as_ref().map(|m| m.1.clone()),
        memory: memory.map(|m| m.0),
        tools_source: tools.as_ref().map(|t| t.1.clone()),
        tools: tools.map(|t| t.0),
        mcp_servers: mcp_servers(agent_dir),
        phantomchat_principal: phantomchat_principal(agent_dir),
    })
}

/// Best effort, like the TypeScript: a corrupt mcp.json is the doctor's job.
fn mcp_servers(dir: &Path) -> Option<Vec<String>> {
    let raw = std::fs::read_to_string(dir.join("mcp.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let mut keys: Vec<String> = v.get("mcpServers")?.as_object()?.keys().cloned().collect();
    if keys.is_empty() {
        return None;
    }
    keys.sort();
    Some(keys)
}

fn phantomchat_principal(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("phantomchat.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.get("allowed_npubs")?.as_array().map(|a| !a.is_empty()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("pbot-persona-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn missing_identity_is_not_found() {
        let d = tmp("none");
        assert!(matches!(load(&d), Err(LoadError::NotFound)));
    }

    #[test]
    fn facts_then_soul_and_first_tools_file_wins() {
        let d = tmp("full");
        std::fs::write(d.join("IDENTITY.md"), "who").unwrap();
        std::fs::write(d.join("SOUL.md"), "how").unwrap();
        std::fs::write(d.join("AGENTS.md"), "agents").unwrap();
        std::fs::write(d.join("tools.md"), "tools").unwrap();
        std::fs::write(d.join("mcp.json"), r#"{"mcpServers":{"b":{},"a":{}}}"#).unwrap();
        std::fs::write(
            d.join("phantomchat.json"),
            r#"{"allowed_npubs":["npub1x"]}"#,
        )
        .unwrap();
        let p = load(&d).unwrap();
        assert_eq!(p.boot, "who\n\nhow");
        assert_eq!(p.identity_source, "IDENTITY.md+SOUL.md");
        assert_eq!(p.tools.as_deref(), Some("tools"));
        assert_eq!(p.tools_source.as_deref(), Some("tools.md"));
        assert_eq!(p.memory, None);
        assert_eq!(p.mcp_servers, Some(vec!["a".into(), "b".into()]));
        assert!(p.phantomchat_principal);
    }

    #[test]
    fn boot_beats_identity_and_corrupt_side_files_are_ignored() {
        let d = tmp("boot");
        std::fs::write(d.join("BOOT.md"), "boot").unwrap();
        std::fs::write(d.join("IDENTITY.md"), "ignored").unwrap();
        std::fs::write(d.join("mcp.json"), "{").unwrap();
        std::fs::write(d.join("phantomchat.json"), r#"{"allowed_npubs":[]}"#).unwrap();
        let p = load(&d).unwrap();
        assert_eq!(p.boot, "boot");
        assert_eq!(p.identity_source, "BOOT.md");
        assert_eq!(p.mcp_servers, None);
        assert!(!p.phantomchat_principal);
    }
}
