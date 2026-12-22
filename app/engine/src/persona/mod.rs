//! Persona files (src/persona/loader.ts `loadPersona`), ported for R1 so the
//! turn engine (R3) can build the system prompt natively (#861).

use std::io;
use std::path::Path;

pub mod archive;
pub mod prompt;
pub mod scaffold;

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

const BECH32_CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

fn bech32_polymod(values: &[u8]) -> u32 {
    const GEN: [u32; 5] = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
    let mut chk: u32 = 1;
    for &v in values {
        let top = chk >> 25;
        chk = ((chk & 0x1ff_ffff) << 5) ^ u32::from(v);
        for (i, g) in GEN.iter().enumerate() {
            if (top >> i) & 1 == 1 {
                chk ^= g;
            }
        }
    }
    chk
}

/// `decodeNpubToHex`: an `npub1…` NIP-19 key (lowercase bech32, not bech32m)
/// or 64 hex digits → lowercase hex. Anything nostr-tools would refuse is None.
pub fn decode_npub_to_hex(input: &str) -> Option<String> {
    let trimmed = crate::js::trim(input);
    if let Some(rest) = trimmed.strip_prefix("npub1") {
        if trimmed.len() > 5000
            || !trimmed
                .bytes()
                .all(|b| (33..=126).contains(&b) && !b.is_ascii_uppercase())
            || rest.len() < 6
        {
            return None;
        }
        let mut values = Vec::with_capacity(rest.len());
        for c in rest.bytes() {
            values.push(BECH32_CHARSET.iter().position(|&x| x == c)? as u8);
        }
        let mut check = vec![3u8, 3, 3, 3, 0, 14, 16, 21, 2]; // hrp "npub" expanded
        check.extend_from_slice(&values);
        if bech32_polymod(&check) != 1 {
            return None;
        }
        let words = &values[..values.len() - 6];
        let mut acc: u32 = 0;
        let mut bits = 0;
        let mut out = Vec::with_capacity(32);
        for &w in words {
            acc = (acc << 5) | u32::from(w);
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        if bits >= 5 || (acc & ((1 << bits) - 1)) != 0 || out.len() != 32 {
            return None;
        }
        return Some(out.iter().map(|b| format!("{b:02x}")).collect());
    }
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(trimmed.to_ascii_lowercase());
    }
    None
}

/// `decodeAllowedNpubs`: decode each entry, skipping anything that doesn't parse.
pub fn decode_allowed_npubs(npubs: &[String]) -> Vec<String> {
    npubs.iter().filter_map(|n| decode_npub_to_hex(n)).collect()
}

/// `loadPhantomchatPersonaConfig(...).allowedHex` as far as the screener needs
/// it: `phantomchat.json`'s `allowed_npubs`, decoded to lowercase hex.
pub fn phantomchat_allowed_hex(dir: &Path) -> Vec<String> {
    let Some(raw) = std::fs::read_to_string(dir.join("phantomchat.json")).ok() else {
        return Vec::new();
    };
    let Some(v) = serde_json::from_str::<serde_json::Value>(&raw).ok() else {
        return Vec::new();
    };
    let npubs: Vec<String> = v
        .get("allowed_npubs")
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    decode_allowed_npubs(&npubs)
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

    #[test]
    fn npub_decodes_to_hex_and_bad_entries_are_skipped() {
        // Recorded from TypeScript `npubEncode("0102…20")`.
        let npub = "npub1qypqxpq9qcrsszg2pvxq6rs0zqg3yyc5z5tpwxqergd3c8g7rusqdknev3";
        let hex = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
        assert_eq!(decode_npub_to_hex(npub).as_deref(), Some(hex));
        assert_eq!(
            decode_npub_to_hex(&hex.to_uppercase()).as_deref(),
            Some(hex)
        );
        let mut bad = npub.to_string();
        bad.pop();
        bad.push('q');
        assert_eq!(decode_npub_to_hex(&bad), None, "bad checksum");
        assert_eq!(decode_npub_to_hex("npub1x"), None);
        assert_eq!(decode_npub_to_hex("nsec1notakey"), None);
        let d = tmp("npub");
        std::fs::write(
            d.join("phantomchat.json"),
            format!("{{\"allowed_npubs\":[\"npub1x\",\"{npub}\",\"{hex}\"]}}"),
        )
        .unwrap();
        assert_eq!(
            phantomchat_allowed_hex(&d),
            vec![hex.to_string(), hex.to_string()]
        );
        assert!(phantomchat_allowed_hex(&tmp("npub-missing")).is_empty());
    }
}
