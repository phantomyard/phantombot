//! Read-only state for the TUI's screens (`src/tui/snapshot.ts`), R8.
//!
//! The whole point of the dashboard is that **state is rendered, not
//! remembered** — so this module's job is to turn what is actually on disk into
//! plain data, and to do it without changing anything. Nothing here writes; the
//! side-effecting half lives in `actions.ts`.
//!
//! Two rules it follows throughout:
//!
//!   - **Reuse the readers the CLI uses.** Persona listing, config layering,
//!     harness resolution and vault access all come from the same functions
//!     `phantombot persona`, `doctor` and `vault` call. Where a number has no
//!     existing reader (row counts), it is read with a direct read-only SQL
//!     query rather than a reimplemented parser.
//!   - **Every field is optional and every read is individually guarded.** A
//!     dashboard that throws because one persona has a half-written config is
//!     worse than a dashboard with one blank cell — the user opened it precisely
//!     because something is wrong.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::config::harness_availability::resolve_harness_availability;
use crate::config::native_key_copy::persona_dir;
use crate::config::persona_config::{get_in, read_config_toml, read_persona_toml};
use crate::config::Config;
use crate::js;
use crate::memory::api::Result;
use crate::memory::config::embedding_space_for_config;
use crate::persona_complete::{
    default_local_chain, persona_completeness, PersonaCompleteness, PersonaCompletenessDeps,
};
use crate::persona_default::list_persona_dirs;
use crate::services::autostart_boot::{probe_boot_state, BootStatePaths};
use crate::services::platform::default_service_control;
use crate::turn::chain::{harness_chain_ids, native_api_key_name_for};
use crate::turn::nightly::nightly_health;
use crate::vault::{identity, store};
use crate::version::VERSION;
use crate::voice::{provider_hears_voice, VoiceProvider};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSource {
    Persona,
    Global,
    Default,
}

impl ConfigSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigSource::Persona => "persona",
            ConfigSource::Global => "global",
            ConfigSource::Default => "default",
        }
    }
}

/// Where each effective setting came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigSources {
    pub brain: ConfigSource,
    pub channels: ConfigSource,
    pub embeddings: ConfigSource,
    pub voice: ConfigSource,
}

pub fn source_of(
    persona_toml: &toml::Table,
    global_toml: &toml::Table,
    path: &[&str],
) -> ConfigSource {
    if get_in(persona_toml, path).is_some() {
        return ConfigSource::Persona;
    }
    if get_in(global_toml, path).is_some() {
        return ConfigSource::Global;
    }
    ConfigSource::Default
}

pub fn config_sources_of(persona_toml: &toml::Table, global_toml: &toml::Table) -> ConfigSources {
    ConfigSources {
        brain: source_of(persona_toml, global_toml, &["harnesses", "chain"]),
        channels: source_of(persona_toml, global_toml, &["channels"]),
        embeddings: source_of(persona_toml, global_toml, &["embeddings"]),
        voice: source_of(persona_toml, global_toml, &["voice"]),
    }
}

/// Open a SQLite file read-only, or `None` if it is not there / not readable.
fn open_readonly(path: &Path) -> Option<Connection> {
    if path.as_os_str().is_empty() || !path.exists() {
        return None;
    }
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()
}

/// Run a scalar count against an open database; `None` on any SQL failure.
fn count_plain(db: Option<&Connection>, sql: &str) -> Option<i64> {
    let db = db?;
    db.query_row(sql, [], |r| r.get::<_, i64>(0)).ok()
}

fn count_persona(db: Option<&Connection>, sql: &str, persona: &str) -> Option<i64> {
    let db = db?;
    db.query_row(sql, [persona], |r| r.get::<_, i64>(0)).ok()
}

fn oldest_journal_day(db: Option<&Connection>, persona: &str) -> Option<String> {
    let db = db?;
    let row: Option<String> = db
        .query_row(
            "SELECT MIN(day) AS d FROM journal_entries WHERE persona = ?",
            [persona],
            |r| r.get(0),
        )
        .ok()?;
    row
}

fn drawer_counts(db: Option<&Connection>, persona: &str) -> Option<BTreeMap<String, i64>> {
    let db = db?;
    let mut st = db
        .prepare("SELECT kind, COUNT(*) AS n FROM drawer_entries WHERE persona = ? GROUP BY kind")
        .ok()?;
    let rows = st
        .query_map([persona], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })
        .ok()?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (kind, n) = row.ok()?;
        out.insert(kind, n);
    }
    Some(out)
}

fn bytes_of(path: &Path) -> Option<u64> {
    if path.as_os_str().is_empty() || !path.exists() {
        return None;
    }
    std::fs::metadata(path).ok().map(|m| m.len())
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemoryEmbedding {
    pub provider: String,
    pub model: String,
    pub dimensions: i64,
    /// Space fingerprint — what makes old vectors visible or invisible.
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemorySnapshot {
    pub db_path: String,
    pub db_bytes: Option<u64>,
    pub journal_rows: Option<i64>,
    pub oldest_journal_day: Option<String>,
    pub drawer_counts: Option<BTreeMap<String, i64>>,
    pub kb_notes: Option<i64>,
    pub kb_links: Option<i64>,
    /// Embedding space in force, or `None` when embeddings are off.
    pub embedding: Option<MemoryEmbedding>,
    /// Chunks carrying a vector in the CURRENT space vs total indexed chunks.
    pub indexed_in_space: Option<i64>,
    pub indexed_total: Option<i64>,
}

/// The three prompt files a persona is BUILT from, as paths plus presence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityFile {
    pub name: String,
    pub path: String,
    pub present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySnapshot {
    pub files: Vec<IdentityFile>,
    /// One-line self-description, lifted from IDENTITY.md's first prose line.
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelState {
    Connected,
    Broken,
    Off,
}

impl ChannelState {
    pub fn as_str(self) -> &'static str {
        match self {
            ChannelState::Connected => "connected",
            ChannelState::Broken => "broken",
            ChannelState::Off => "off",
        }
    }
}

/// A channel as a STATE, not a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelDetail {
    pub id: String,
    pub label: String,
    pub state: ChannelState,
    /// The line under the label: who may talk to it, or why it is not up.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NightlySnapshot {
    pub status: String,
    pub detail: String,
    pub last_run: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeKey {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHarness {
    pub id: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PersonaSnapshot {
    pub name: String,
    pub dir: String,
    pub is_default: bool,
    /// Does the daemon start this persona?
    pub autostart: bool,
    /// HOW the persona autostarts when it is served: "login" | "boot".
    pub autostart_mode: String,
    /// Is this persona served ONLY because it is the default?
    pub autostart_via_default: bool,
    /// Harness chain as configured, and the first one whose binary resolves.
    pub chain: Vec<String>,
    /// The vault key each NATIVE chain entry reads.
    pub native_keys: Vec<NativeKey>,
    pub resolved_harness: Option<ResolvedHarness>,
    /// Whether the persona has recorded a brain of its OWN.
    pub brain_configured: bool,
    pub channels: Vec<String>,
    pub voice_provider: Option<String>,
    /// Vault name selected by an endpoint-based voice provider.
    pub voice_key_env: Option<String>,
    /// The configured voice NAME for that provider ("en-US-JennyNeural").
    pub voice_name: Option<String>,
    /// Whether the configured provider can transcribe, not just speak.
    pub voice_hears: bool,
    pub identity: IdentitySnapshot,
    pub channel_details: Vec<ChannelDetail>,
    pub nightly: Option<NightlySnapshot>,
    /// Secret NAMES only. Values are never read into the TUI.
    pub secret_names: Option<Vec<String>>,
    pub mcp_servers: Option<usize>,
    pub memory: MemorySnapshot,
    pub completeness: PersonaCompleteness,
    /// Where the effective value came from; absence means inherit.
    pub config_sources: Option<ConfigSources>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HostSnapshot {
    pub version: String,
    /// Is the phantombot SERVICE up? Deliberately not inferred from this
    /// process; `None` until `probe_service_active` answers.
    pub service_active: Option<bool>,
    pub update_channel: String,
    pub default_persona: String,
    pub personas_dir: String,
    pub personas: Vec<PersonaSnapshot>,
}

/// Which channels does this persona actually have configured?
pub fn channels_for(config: &Config, dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let telegram = config.channels.get("telegram");
    let stated = config
        .channels
        .get("telegramStated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if js::truthy(telegram) || stated {
        out.push("telegram".to_string());
    }
    if dir.join("phantomchat.json").exists() {
        out.push("chat".to_string());
    }
    if out.is_empty() {
        out.push("cli only".to_string());
    }
    out
}

/// The prompt files, in the order the settings screen lists them.
pub const IDENTITY_FILES: [&str; 3] = ["SOUL.md", "IDENTITY.md", "AGENTS.md"];

pub fn read_identity(dir: &Path) -> IdentitySnapshot {
    let files = IDENTITY_FILES
        .iter()
        .map(|name| {
            let path = dir.join(name);
            IdentityFile {
                name: (*name).to_string(),
                path: path.to_string_lossy().into_owned(),
                present: path.exists(),
            }
        })
        .collect();
    let identity_path = dir.join("IDENTITY.md");
    let description = std::fs::read_to_string(&identity_path)
        .ok()
        .and_then(|raw| {
            // First non-blank, non-heading line: headings are the persona's name.
            for line in raw.split('\n') {
                let text = js::trim(line);
                if text.is_empty() || text.starts_with('#') || text.starts_with('>') {
                    continue;
                }
                let units: Vec<u16> = text.encode_utf16().collect();
                return Some(if units.len() > 120 {
                    format!("{}…", String::from_utf16_lossy(&units[..119]))
                } else {
                    text.to_string()
                });
            }
            None
        });
    IdentitySnapshot { files, description }
}

/// Channels as states. Mirrors `channels_for` but keeps the reason a channel
/// is down — see [`ChannelDetail`].
pub fn channel_details_for(config: &Config, dir: &Path) -> Vec<ChannelDetail> {
    let mut out: Vec<ChannelDetail> = Vec::new();
    let telegram = config.channels.get("telegram");
    if js::truthy(telegram) {
        let allowed: Vec<i64> = telegram
            .and_then(|t| t.get("allowedUserIds"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        out.push(ChannelDetail {
            id: "telegram".to_string(),
            label: "Telegram".to_string(),
            state: ChannelState::Connected,
            detail: if allowed.is_empty() {
                "open to anyone who finds the bot".to_string()
            } else {
                let ids: Vec<String> = allowed.iter().map(i64::to_string).collect();
                format!("allowed  {}", ids.join(", "))
            },
        });
    } else if config
        .channels
        .get("telegramStated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        out.push(ChannelDetail {
            id: "telegram".to_string(),
            label: "Telegram".to_string(),
            state: ChannelState::Broken,
            detail: "configured but no token resolved — it will answer nobody".to_string(),
        });
    } else {
        out.push(ChannelDetail {
            id: "telegram".to_string(),
            label: "Telegram".to_string(),
            state: ChannelState::Off,
            detail: "not configured".to_string(),
        });
    }
    out.push(if dir.join("phantomchat.json").exists() {
        ChannelDetail {
            id: "chat".to_string(),
            label: "phantomchat".to_string(),
            state: ChannelState::Connected,
            detail: "nostr DMs · phantomchat.json".to_string(),
        }
    } else {
        ChannelDetail {
            id: "chat".to_string(),
            label: "phantomchat".to_string(),
            state: ChannelState::Off,
            detail: "not configured".to_string(),
        }
    });
    out
}

/// The configured voice name for whichever provider is selected.
pub fn voice_name_of(config: &Config) -> Option<String> {
    let voice = &config.voice;
    let provider = voice.get("provider")?.as_str()?;
    let field = |section: &str, key: &str| -> Option<String> {
        voice.get(section)?.get(key)?.as_str().map(str::to_string)
    };
    match provider {
        "azure_edge" => field("azure_edge", "voice"),
        "openai-compatible" => field("openaiCompatible", "voice"),
        "elevenlabs" => field("elevenlabs", "voiceId"),
        _ => None,
    }
}

fn voice_hears(config: &Config) -> bool {
    if config.voice.is_null() {
        return false;
    }
    config
        .voice
        .get("provider")
        .and_then(Value::as_str)
        .and_then(VoiceProvider::parse)
        .map(provider_hears_voice)
        .unwrap_or(false)
}

/// Read the memory/KB counts and the configured embedding space.
pub fn read_memory(config: &Config, persona: &str) -> MemorySnapshot {
    read_memory_at(config, persona, &crate::memory::index_path(persona))
}

pub(crate) fn read_memory_at(config: &Config, persona: &str, index_path: &Path) -> MemorySnapshot {
    let db_path = &config.memory_db_path;
    let mut snapshot = MemorySnapshot {
        db_path: db_path.to_string_lossy().into_owned(),
        db_bytes: bytes_of(db_path),
        journal_rows: None,
        oldest_journal_day: None,
        drawer_counts: None,
        kb_notes: None,
        kb_links: None,
        embedding: None,
        indexed_in_space: None,
        indexed_total: None,
    };

    let db = open_readonly(db_path);
    if db.is_some() {
        snapshot.journal_rows = count_persona(
            db.as_ref(),
            "SELECT COUNT(*) AS n FROM journal_entries WHERE persona = ?",
            persona,
        );
        // Verbatim from snapshot.ts: the query names `day`, which is not a
        // column of journal_entries (`date`) — guarded, so the field stays
        // `None` exactly as in TypeScript.
        snapshot.oldest_journal_day = oldest_journal_day(db.as_ref(), persona);
        snapshot.drawer_counts = drawer_counts(db.as_ref(), persona);
    }

    // The search index is a SEPARATE database, per persona.
    let index_db = open_readonly(index_path);
    if index_db.is_some() {
        snapshot.kb_notes = count_plain(
            index_db.as_ref(),
            "SELECT COUNT(*) AS n FROM files WHERE path LIKE 'kb/%'",
        );
        snapshot.kb_links = count_plain(index_db.as_ref(), "SELECT COUNT(*) AS n FROM note_links");
        snapshot.indexed_total = count_plain(index_db.as_ref(), "SELECT COUNT(*) AS n FROM leaves");
        snapshot.indexed_in_space = count_plain(
            index_db.as_ref(),
            "SELECT COUNT(*) AS n FROM note_embeddings",
        );
    }

    if let Some(space) = embedding_space_for_config(&config.embeddings) {
        snapshot.embedding = Some(MemoryEmbedding {
            provider: space.provider,
            model: space.model,
            dimensions: space.dimensions,
            fingerprint: space.fingerprint,
        });
    }

    snapshot
}

/// Snapshot one persona. `config` must be that persona's EFFECTIVE config
/// (`load_for_persona`), never the default layer.
pub fn persona_snapshot(config: &Config, host: &Config, name: &str) -> PersonaSnapshot {
    persona_snapshot_with(config, host, name, None)
}

/// [`persona_snapshot`] with a test seam for the boot-state probe.
pub fn persona_snapshot_with(
    config: &Config,
    host: &Config,
    name: &str,
    probe_boot: Option<&dyn Fn(&str) -> bool>,
) -> PersonaSnapshot {
    let dir = persona_dir(&config.personas_dir, name);
    // The chain the RUNTIME would use — the persona's own record first, then
    // the bare chain.
    let chain = harness_chain_ids(config, Some(name)).to_vec();
    let native_keys: Vec<NativeKey> = chain
        .iter()
        .filter_map(|id| {
            native_api_key_name_for(config, id).map(|key| NativeKey {
                id: id.clone(),
                name: key,
            })
        })
        .collect();

    let global_toml = read_config_toml(&host.config_path).unwrap_or_else(|_| toml::Table::new());
    let persona_toml =
        read_persona_toml(&host.personas_dir, name).unwrap_or_else(|_| toml::Table::new());

    let path_env = std::env::var("PATH").unwrap_or_default();
    let mut resolved_harness: Option<ResolvedHarness> = None;
    for id in &chain {
        let resolved = resolve_harness_availability(config, id, &path_env)
            .and_then(|a| a.resolved)
            .filter(|p| !p.is_empty());
        if let Some(path) = resolved {
            resolved_harness = Some(ResolvedHarness {
                id: id.clone(),
                path,
            });
            break;
        }
    }

    // A brain of the persona's OWN — recorded chain counts, whether or not a
    // harness on it resolves.
    let brain_configured = default_local_chain(config, name).is_some();

    // Secret NAMES only — the vault is opened, listed, and closed. No screen
    // ever holds a secret VALUE.
    let secret_names: Option<Vec<String>> = identity::read_secret(&dir)
        .and_then(|key| store::Vault::open_existing(&dir, &key).ok())
        .and_then(|vault| vault.list().ok());

    // Registered MCP servers — a count, off the persona's own registry file.
    let mcp_servers = crate::mcp_registry::load_registry(&dir)
        .ok()
        .map(|r| r.mcp_servers.len());

    let health = nightly_health(&dir, js::now_ms(), None, None);
    let nightly = Some(NightlySnapshot {
        status: health.status.as_str().to_string(),
        detail: health.detail,
        last_run: health.last_run,
    });

    let on_list = host
        .autostart_personas
        .as_ref()
        .is_some_and(|list| list.iter().any(|n| n == name));
    let is_default = host.default_persona == name;
    let served = on_list || is_default;
    let mut autostart_mode = host
        .autostart_modes
        .as_ref()
        .and_then(|m| m.get(name))
        .cloned();
    if autostart_mode.is_none() && served {
        let boot = match probe_boot {
            Some(probe) => probe(name),
            None => {
                let mut opts = BootStatePaths::default();
                probe_boot_state(name, &mut opts)
            }
        };
        autostart_mode = Some(if boot { "boot" } else { "login" }.to_string());
    }

    PersonaSnapshot {
        name: name.to_string(),
        dir: dir.to_string_lossy().into_owned(),
        is_default,
        autostart: served,
        autostart_mode: autostart_mode.unwrap_or_else(|| "login".to_string()),
        autostart_via_default: served && !on_list,
        chain,
        native_keys,
        resolved_harness,
        brain_configured,
        channels: channels_for(config, &dir),
        voice_provider: config
            .voice
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_string),
        voice_key_env: config
            .voice
            .get("openaiCompatible")
            .and_then(|v| v.get("keyEnv"))
            .and_then(Value::as_str)
            .map(str::to_string),
        voice_name: voice_name_of(config),
        voice_hears: voice_hears(config),
        identity: read_identity(&dir),
        channel_details: channel_details_for(config, &dir),
        nightly,
        secret_names,
        mcp_servers,
        memory: read_memory(config, name),
        completeness: persona_completeness(config, name, &PersonaCompletenessDeps::default()),
        config_sources: Some(config_sources_of(&persona_toml, &global_toml)),
    }
}

/// Snapshot the whole host: every persona on disk, each judged on its OWN
/// config layer.
pub fn host_snapshot() -> Result<HostSnapshot> {
    let host = crate::config::load::load(None)?;
    let names = list_persona_dirs(&host);
    let mut personas = Vec::new();
    for name in names {
        let config = crate::config::load::load_for_persona(&name)?;
        personas.push(persona_snapshot(&config, &host, &name));
    }
    Ok(HostSnapshot {
        version: VERSION.to_string(),
        service_active: None,
        update_channel: host
            .update_channel
            .clone()
            .unwrap_or_else(|| "stable".to_string()),
        default_persona: host.default_persona.clone(),
        personas_dir: host.personas_dir.to_string_lossy().into_owned(),
        personas,
    })
}

/// Is the phantombot service up?
///
/// Deliberately NOT part of [`host_snapshot`]: this asks the host's service
/// manager, and screens render from disk state immediately; this fills its
/// badge in when it arrives.
pub fn probe_service_active() -> Option<bool> {
    Some(default_service_control().is_active())
}

/// KB note count straight off the filesystem, for a persona with no index yet.
pub fn count_kb_files(dir: &Path) -> Option<usize> {
    let kb = dir.join("kb");
    if !kb.exists() {
        return None;
    }
    fn walk(path: &Path, n: &mut usize) -> std::io::Result<()> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let p = entry.path();
            if entry.file_type()?.is_dir() {
                walk(&p, n)?;
            } else if entry.file_name().to_string_lossy().ends_with(".md") {
                *n += 1;
            }
        }
        Ok(())
    }
    let mut n = 0usize;
    walk(&kb, &mut n).ok()?;
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ClaudeHarness, Harnesses, PiHarness};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn base_config() -> Config {
        Config {
            default_persona: "omar".into(),
            autostart_personas: None,
            autostart_modes: None,
            persona_layer: None,
            harness_idle_timeout_ms: 0,
            harness_hard_timeout_ms: 0,
            harness_soft_timeout_ms: None,
            harness_nudge_cap: None,
            harness_tool_timeout_ms: None,
            harness_thinking_timeout_ms: None,
            harness_startup_timeout_ms: 0,
            personas_dir: PathBuf::from("/tmp/personas"),
            memory_db_path: PathBuf::from("/tmp/memory.sqlite"),
            config_path: PathBuf::from("/tmp/config.toml"),
            harnesses: Harnesses {
                chain: vec!["mystery".into()],
                personas: None,
                own_bins: None,
                instances: None,
                claude: ClaudeHarness {
                    bin: "claude".into(),
                    model: String::new(),
                    fallback_model: String::new(),
                },
                pi: PiHarness {
                    bin: "pi".into(),
                    ..Default::default()
                },
                codex: None,
            },
            channels: serde_json::Value::Null,
            telegram_streaming: None,
            prompt_cache: None,
            tick: None,
            chattiness: None,
            update_channel: None,
            vault_agent_env: None,
            embeddings: serde_json::Value::Null,
            retrieval: None,
            durable_facts: None,
            voice: serde_json::Value::Null,
            jev: None,
            p2p: None,
        }
    }

    fn seed_memory_db(path: &Path) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE journal_entries (id TEXT, persona TEXT, date TEXT, content TEXT);
             CREATE TABLE drawer_entries (id TEXT, persona TEXT, kind TEXT, content TEXT);
             INSERT INTO journal_entries VALUES ('a', 'alice', '2026-12-20', 'one');
             INSERT INTO journal_entries VALUES ('b', 'alice', '2026-12-21', 'two');
             INSERT INTO journal_entries VALUES ('c', 'bob', '2026-12-19', 'other');
             INSERT INTO drawer_entries VALUES ('d', 'alice', 'lessons', 'l');
             INSERT INTO drawer_entries VALUES ('e', 'alice', 'lessons', 'l2');
             INSERT INTO drawer_entries VALUES ('f', 'alice', 'decisions', 'd');
             INSERT INTO drawer_entries VALUES ('g', 'bob', 'norms', 'n');",
        )
        .unwrap();
    }

    fn seed_index_db(path: &Path) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE files (path TEXT);
             CREATE TABLE note_links (src_path TEXT);
             CREATE TABLE note_embeddings (path TEXT);
             INSERT INTO files VALUES ('kb/a.md'), ('kb/b.md'), ('memory/x.md');
             INSERT INTO note_links VALUES ('a'), ('b'), ('c'), ('d');
             INSERT INTO note_embeddings VALUES ('a'), ('b'), ('c'), ('d'), ('e');",
        )
        .unwrap();
    }

    fn temp_dir() -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let d = std::env::temp_dir().join(format!(
            "phantombot-snapshot-test-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn config_sources_follow_persona_global_default() {
        let persona: toml::Table =
            "harnesses = { chain = ['custom'] }\n[embeddings]\nprovider = 'none'\n"
                .parse()
                .unwrap();
        let global: toml::Table = "[harnesses]\nchain = ['claude']\n[voice]\nprovider = 'none'\n"
            .parse()
            .unwrap();
        let s = config_sources_of(&persona, &global);
        assert_eq!(s.brain, ConfigSource::Persona);
        assert_eq!(s.embeddings, ConfigSource::Persona);
        assert_eq!(s.voice, ConfigSource::Global);
        assert_eq!(s.channels, ConfigSource::Default);
        assert_eq!(ConfigSource::Persona.as_str(), "persona");
    }

    #[test]
    fn identity_files_and_description() {
        let dir = temp_dir();
        std::fs::write(dir.join("SOUL.md"), "s").unwrap();
        std::fs::write(
            dir.join("IDENTITY.md"),
            "# Alice\n\n> quote\n\nProduct lead.\n",
        )
        .unwrap();
        let id = read_identity(&dir);
        let names: Vec<&str> = id.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["SOUL.md", "IDENTITY.md", "AGENTS.md"]);
        assert!(id.files[0].present && id.files[1].present && !id.files[2].present);
        assert!(id.files[0].path.ends_with("SOUL.md"));
        assert_eq!(id.description.as_deref(), Some("Product lead."));

        let long = "x".repeat(130);
        std::fs::write(dir.join("IDENTITY.md"), format!("{long}\n")).unwrap();
        let truncated = read_identity(&dir).description.unwrap();
        assert_eq!(truncated.encode_utf16().count(), 120);
        assert!(truncated.ends_with('…'));

        std::fs::remove_file(dir.join("IDENTITY.md")).unwrap();
        assert_eq!(read_identity(&dir).description, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn channels_and_details() {
        let dir = temp_dir();
        let mut config = base_config();
        config.channels = serde_json::json!({
            "telegram": { "allowedUserIds": [1, 2] },
            "telegramStated": true
        });
        assert_eq!(channels_for(&config, &dir), vec!["telegram"]);
        let details = channel_details_for(&config, &dir);
        assert_eq!(details[0].id, "telegram");
        assert_eq!(details[0].state, ChannelState::Connected);
        assert_eq!(details[0].detail, "allowed  1, 2");
        assert_eq!(details[1].state, ChannelState::Off);
        assert_eq!(details[1].detail, "not configured");
        assert_eq!(ChannelState::Connected.as_str(), "connected");

        std::fs::write(dir.join("phantomchat.json"), "{}").unwrap();
        assert_eq!(channels_for(&config, &dir), vec!["telegram", "chat"]);
        let details = channel_details_for(&config, &dir);
        assert_eq!(details[1].state, ChannelState::Connected);
        assert_eq!(details[1].detail, "nostr DMs · phantomchat.json");

        config.channels = serde_json::json!({
            "telegram": { "allowedUserIds": [] },
            "telegramStated": true
        });
        assert_eq!(
            channel_details_for(&config, &dir)[0].detail,
            "open to anyone who finds the bot"
        );

        config.channels = serde_json::json!({ "telegramStated": true });
        assert_eq!(channels_for(&config, &dir), vec!["telegram", "chat"]);
        let d = &channel_details_for(&config, &dir)[0];
        assert_eq!(d.state, ChannelState::Broken);
        assert_eq!(
            d.detail,
            "configured but no token resolved — it will answer nobody"
        );

        let empty = temp_dir();
        assert_eq!(channels_for(&config, &empty), vec!["telegram"]);
        config.channels = serde_json::Value::Null;
        assert_eq!(channels_for(&config, &empty), vec!["cli only"]);
        assert_eq!(
            channel_details_for(&config, &empty)[0].state,
            ChannelState::Off
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn voice_name_key_env_and_hears() {
        let mut config = base_config();
        config.voice = serde_json::json!({
            "provider": "openai-compatible",
            "openaiCompatible": { "voice": "nova", "keyEnv": "PHANTOMBOT_VOICE_OPENAI_COMPATIBLE_API_KEY" }
        });
        assert_eq!(voice_name_of(&config).as_deref(), Some("nova"));
        assert!(voice_hears(&config));
        assert_eq!(
            config
                .voice
                .get("openaiCompatible")
                .and_then(|v| v.get("keyEnv"))
                .and_then(Value::as_str),
            Some("PHANTOMBOT_VOICE_OPENAI_COMPATIBLE_API_KEY")
        );

        config.voice = serde_json::json!({
            "provider": "elevenlabs",
            "elevenlabs": { "voiceId": "v1" }
        });
        assert_eq!(voice_name_of(&config).as_deref(), Some("v1"));
        assert!(voice_hears(&config));

        config.voice = serde_json::json!({
            "provider": "azure_edge",
            "azure_edge": { "voice": "en-US-JennyNeural" }
        });
        assert_eq!(voice_name_of(&config).as_deref(), Some("en-US-JennyNeural"));
        assert!(!voice_hears(&config));

        config.voice = serde_json::json!({ "provider": "none" });
        assert_eq!(voice_name_of(&config), None);
        assert!(!voice_hears(&config));
        config.voice = serde_json::Value::Null;
        assert_eq!(voice_name_of(&config), None);
        assert!(!voice_hears(&config));
    }

    #[test]
    fn memory_snapshot_reads_counts_and_embedding() {
        let dir = temp_dir();
        let memory_db = dir.join("memory.sqlite");
        let index_db = dir.join("alice.sqlite");
        seed_memory_db(&memory_db);
        seed_index_db(&index_db);

        let mut config = base_config();
        config.memory_db_path = memory_db.clone();
        config.embeddings = serde_json::json!({
            "provider": "gemini",
            "gemini": { "model": "gemini-embedding-001", "dims": 1536 }
        });

        let snap = read_memory_at(&config, "alice", &index_db);
        assert_eq!(snap.db_path, memory_db.to_string_lossy());
        assert!(snap.db_bytes.unwrap() > 0);
        assert_eq!(snap.journal_rows, Some(2));
        // SQL carried verbatim from snapshot.ts names `day`, not `date`.
        assert_eq!(snap.oldest_journal_day, None);
        let drawers = snap.drawer_counts.unwrap();
        assert_eq!(drawers.get("lessons"), Some(&2));
        assert_eq!(drawers.get("decisions"), Some(&1));
        assert!(!drawers.contains_key("norms"));
        assert_eq!(snap.kb_notes, Some(2));
        assert_eq!(snap.kb_links, Some(4));
        assert_eq!(snap.indexed_in_space, Some(5));
        // `leaves` names no table in the current index schema.
        assert_eq!(snap.indexed_total, None);
        let emb = snap.embedding.unwrap();
        assert_eq!(emb.provider, "gemini");
        assert_eq!(emb.model, "gemini-embedding-001");
        assert_eq!(emb.dimensions, 1536);
        assert!(emb.fingerprint.starts_with("v1:"));

        // Missing databases leave every count absent.
        let mut bare = base_config();
        bare.memory_db_path = dir.join("missing.sqlite");
        let empty = read_memory_at(&bare, "alice", &dir.join("missing-index.sqlite"));
        assert_eq!(empty.db_bytes, None);
        assert_eq!(empty.journal_rows, None);
        assert_eq!(empty.drawer_counts, None);
        assert_eq!(empty.kb_notes, None);
        assert_eq!(empty.embedding, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn count_kb_files_counts_markdown_recursively() {
        let dir = temp_dir();
        assert_eq!(count_kb_files(&dir), None);
        std::fs::create_dir_all(dir.join("kb/sub")).unwrap();
        std::fs::write(dir.join("kb/a.md"), "x").unwrap();
        std::fs::write(dir.join("kb/sub/b.md"), "x").unwrap();
        std::fs::write(dir.join("kb/sub/c.txt"), "x").unwrap();
        assert_eq!(count_kb_files(&dir), Some(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persona_snapshot_assembles_fields() {
        let root = temp_dir();
        let personas_dir = root.join("personas");
        let dir = personas_dir.join("alice");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SOUL.md"), "s").unwrap();
        std::fs::write(dir.join("IDENTITY.md"), "# Alice\n\nProduct lead.\n").unwrap();
        std::fs::write(dir.join("phantomchat.json"), "{}").unwrap();
        let config_path = root.join("config.toml");
        std::fs::write(&config_path, "[harnesses]\nchain = [\"claude\"]\n").unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "[embeddings]\nprovider = \"gemini\"\n",
        )
        .unwrap();
        let memory_db = root.join("memory.sqlite");
        seed_memory_db(&memory_db);

        let mut config = base_config();
        config.personas_dir = personas_dir.clone();
        config.config_path = config_path.clone();
        config.memory_db_path = memory_db;
        config.channels = serde_json::json!({ "telegramStated": true });
        config.voice = serde_json::json!({ "provider": "none" });
        config.embeddings = serde_json::json!({ "provider": "none" });

        let mut host = base_config();
        host.default_persona = "alice".into();
        host.personas_dir = personas_dir.clone();
        host.config_path = config_path;
        host.autostart_personas = None;
        host.autostart_modes = None;

        let snap = persona_snapshot_with(&config, &host, "alice", Some(&|_| true));
        assert_eq!(snap.name, "alice");
        assert_eq!(snap.dir, dir.to_string_lossy());
        assert!(snap.is_default);
        assert!(snap.autostart);
        assert_eq!(snap.autostart_mode, "boot");
        assert!(snap.autostart_via_default);
        assert_eq!(snap.chain, vec!["mystery"]);
        assert!(snap.native_keys.is_empty());
        assert_eq!(snap.resolved_harness, None);
        assert!(!snap.brain_configured);
        assert_eq!(snap.channels, vec!["telegram", "chat"]);
        assert_eq!(snap.voice_provider.as_deref(), Some("none"));
        assert_eq!(snap.voice_key_env, None);
        assert_eq!(snap.voice_name, None);
        assert!(!snap.voice_hears);
        assert_eq!(snap.identity.description.as_deref(), Some("Product lead."));
        assert_eq!(snap.channel_details[0].state, ChannelState::Broken);
        assert_eq!(snap.channel_details[1].state, ChannelState::Connected);
        let nightly = snap.nightly.unwrap();
        assert_eq!(nightly.status, "ok");
        assert_eq!(nightly.last_run, None);
        assert_eq!(snap.secret_names, None);
        assert_eq!(snap.mcp_servers, Some(0));
        assert_eq!(snap.memory.journal_rows, Some(2));
        assert!(!snap.completeness.complete);
        let sources = snap.config_sources.unwrap();
        assert_eq!(sources.brain, ConfigSource::Global);
        assert_eq!(sources.embeddings, ConfigSource::Persona);
        assert_eq!(sources.voice, ConfigSource::Default);
        assert_eq!(sources.channels, ConfigSource::Default);

        // A recorded autostart mode wins over the boot probe.
        let mut recorded = base_config();
        recorded.default_persona = "alice".into();
        recorded.personas_dir = personas_dir.clone();
        recorded.config_path = root.join("config.toml");
        recorded.autostart_personas = Some(vec!["alice".into()]);
        recorded.autostart_modes = Some(
            [("alice".to_string(), "login".to_string())]
                .into_iter()
                .collect(),
        );
        let snap2 = persona_snapshot_with(&config, &recorded, "alice", Some(&|_| true));
        assert_eq!(snap2.autostart_mode, "login");
        assert!(!snap2.autostart_via_default);

        let _ = std::fs::remove_dir_all(&root);
    }
}
