//! `App.tsx`'s derived screen data: the per-screen snapshots read off the
//! loaded host snapshot (R8b).
//!
//! `App.tsx` loads ONE `hostSnapshot()` and derives every screen's view from
//! it: the dashboard's table row, the settings screen's `ConfigureSnapshot`
//! (with the host-wide `canSetDefault` / `canSetRelease` / `releaseChannel`
//! props), the vault screen's `KeysSnapshot`, the System screen's host
//! snapshot and the chat banner's status line. Keeping those derivations here
//! (and not inline in whichever host builds the scene) means every field a
//! screen reads is pinned by a test without a config directory, a vault or a
//! terminal.
//!
//! Deliberately pure: the values come from the already-loaded
//! [`snapshot::HostSnapshot`] and an explicit env value, never from the disk or
//! `std::env` directly, except through the two `*_now` helpers the mount calls.

use super::canvas::Color;
use super::configure::ConfigureSnapshot;
use super::dashboard;
use super::keys::{KeysSnapshot, NativeKey as KeysNativeKey};
use super::snapshot::{HostSnapshot, PersonaSnapshot};
use super::system::{SnapshotPersona, SystemHostSnapshot};
use super::theme::COLOR_BAD;

/// `App.tsx`'s `canSetRelease`: `!process.env.PHANTOMBOT_PERSONA?.trim()`.
///
/// The release ring is a HOST-only setting: a human running the TUI as a
/// persona (the operator sets `PHANTOMBOT_PERSONA` for them) must not be able
/// to change the whole host's update ring from inside one persona.
pub fn can_set_release(env_persona: Option<&str>) -> bool {
    match env_persona {
        Some(value) => value.trim().is_empty(),
        None => true,
    }
}

/// [`can_set_release`] against the process environment (`PHANTOMBOT_PERSONA`).
pub fn can_set_release_now() -> bool {
    can_set_release(std::env::var("PHANTOMBOT_PERSONA").ok().as_deref())
}

/// The chat screen's title-bar status and its loud-state override
/// (`App.tsx`'s `status` / `statusColor` props on `<ChatScreen>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatStatus {
    /// `channel: <ring>` or `channel: <ring> · autostart: <label>`.
    pub status: String,
    /// Red only for the default phantom with nothing starting it.
    pub color: Option<Color>,
}

/// Derive the chat banner from the host and the persona the open session
/// belongs to (`host.personas.find(hp => hp.name === session?.persona)`).
///
/// `persona` is `None` while no session is open or when the session's persona
/// is no longer in the host snapshot: the banner then carries the release ring
/// alone, exactly as the TS early-return does.
pub fn chat_status(persona: Option<&PersonaSnapshot>, host: &HostSnapshot) -> ChatStatus {
    let Some(persona) = persona else {
        return ChatStatus {
            status: format!("channel: {}", host.update_channel),
            color: None,
        };
    };
    // The default phantom's autostart state is the one fact that decides
    // whether it will be here after a reboot; an Off there is LOUD (red).
    let label = if persona.is_default {
        if persona.autostart {
            if persona.autostart_mode.is_empty() {
                "login".to_string()
            } else {
                persona.autostart_mode.clone()
            }
        } else {
            "off".to_string()
        }
    } else if persona.autostart {
        "on".to_string()
    } else {
        "off".to_string()
    };
    let color = if persona.is_default && !persona.autostart {
        Some(COLOR_BAD)
    } else {
        None
    };
    ChatStatus {
        status: format!("channel: {} · autostart: {}", host.update_channel, label),
        color,
    }
}

/// The dashboard's view of one persona (`App.tsx` → `<Dashboard>`).
///
/// `brain` is `resolvedHarness?.id ?? chain[0]`: the harness the table shows,
/// or `None` when the chain is empty (rendered as `—`).
pub fn dashboard_persona(persona: &PersonaSnapshot) -> dashboard::PersonaSnapshot {
    let brain = persona
        .resolved_harness
        .as_ref()
        .map(|h| h.id.clone())
        .or_else(|| persona.chain.first().cloned());
    dashboard::PersonaSnapshot {
        name: persona.name.clone(),
        is_default: persona.is_default,
        autostart: persona.autostart,
        complete: persona.completeness.complete,
        brain,
        channels: persona.channels.clone(),
        memory_db_bytes: persona.memory.db_bytes,
    }
}

/// The dashboard's whole view of the host.
pub fn dashboard_host(host: &HostSnapshot) -> dashboard::HostSnapshot {
    dashboard::HostSnapshot {
        version: host.version.clone(),
        service_active: host.service_active,
        update_channel: host.update_channel.clone(),
        default_persona: host.default_persona.clone(),
        personas_dir: host.personas_dir.clone(),
        personas: host.personas.iter().map(dashboard_persona).collect(),
    }
}

/// The settings screen's snapshot for `persona` (`App.tsx` → `<PersonaDetail>`
/// props plus the fields the screen reads off `PersonaSnapshot`).
///
/// `can_set_release` is the host-only gate ([`can_set_release`]);
/// `can_set_default` is `host.personas.length > 1` — the only phantom on a
/// host is already the default, and there is nothing to switch it to.
pub fn configure_snapshot(
    persona: &PersonaSnapshot,
    host: &HostSnapshot,
    can_set_release: bool,
) -> ConfigureSnapshot {
    // Only SOUL.md / IDENTITY.md are load-bearing (the loader needs one);
    // AGENTS.md is an optional tools-hints file, so its absence must not trip
    // the `required` badge.
    let identity_missing = persona
        .identity
        .files
        .iter()
        .any(|f| !f.present && (f.name == "SOUL.md" || f.name == "IDENTITY.md"));
    ConfigureSnapshot {
        name: persona.name.clone(),
        is_default: persona.is_default,
        autostart: persona.autostart,
        autostart_mode: if persona.autostart_mode.is_empty() {
            None
        } else {
            Some(persona.autostart_mode.clone())
        },
        complete: persona.completeness.complete,
        release_channel: host.update_channel.clone(),
        can_set_default: host.personas.len() > 1,
        can_set_release,
        identity_missing,
        brain_configured: persona.brain_configured,
        resolved_harness: persona.resolved_harness.as_ref().map(|h| h.id.clone()),
        mcp_servers: persona.mcp_servers,
    }
}

/// The vault screen's snapshot for `persona` (`Keys.tsx`'s `props.persona`,
/// narrowed to the fields `expectedSecrets` / `keyRows` read).
pub fn keys_snapshot(persona: &PersonaSnapshot) -> KeysSnapshot {
    KeysSnapshot {
        name: persona.name.clone(),
        channels: persona.channels.clone(),
        native_keys: persona
            .native_keys
            .iter()
            .map(|k| KeysNativeKey {
                id: k.id.clone(),
                name: k.name.clone(),
            })
            .collect(),
        embedding_provider: persona
            .memory
            .embedding
            .as_ref()
            .map(|e| e.provider.clone()),
        voice_provider: persona.voice_provider.clone(),
        voice_key_env: persona.voice_key_env.clone(),
        secret_names: persona.secret_names.clone().unwrap_or_default(),
    }
}

/// The System screen's host snapshot (`systemSnapshot({ ...host,
/// ...(serviceActive === undefined ? {} : { serviceActive }) })`).
pub fn system_host_snapshot(host: &HostSnapshot) -> SystemHostSnapshot {
    SystemHostSnapshot {
        service_active: host.service_active,
        personas: host
            .personas
            .iter()
            .map(|p| SnapshotPersona {
                name: p.name.clone(),
                is_default: p.is_default,
                autostart: p.autostart,
                memory_db_path: p.memory.db_path.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::snapshot::{
        ChannelDetail, ConfigSource, ConfigSources, IdentityFile, IdentitySnapshot,
        MemoryEmbedding, MemorySnapshot, NightlySnapshot,
    };
    use super::super::snapshot::{NativeKey, ResolvedHarness};
    use super::*;
    use crate::persona_complete::{PersonaCompleteness, WizardStep};

    fn persona(name: &str) -> PersonaSnapshot {
        PersonaSnapshot {
            name: name.to_string(),
            dir: format!("/tmp/personas/{name}"),
            is_default: false,
            autostart: false,
            autostart_mode: "login".to_string(),
            autostart_via_default: false,
            chain: Vec::new(),
            native_keys: Vec::new(),
            resolved_harness: None,
            brain_configured: false,
            channels: vec!["cli only".to_string()],
            voice_provider: None,
            voice_key_env: None,
            voice_name: None,
            voice_hears: false,
            identity: IdentitySnapshot {
                files: vec![
                    IdentityFile {
                        name: "SOUL.md".to_string(),
                        path: format!("/tmp/personas/{name}/SOUL.md"),
                        present: true,
                    },
                    IdentityFile {
                        name: "IDENTITY.md".to_string(),
                        path: format!("/tmp/personas/{name}/IDENTITY.md"),
                        present: true,
                    },
                ],
                description: None,
            },
            channel_details: Vec::<ChannelDetail>::new(),
            nightly: None::<NightlySnapshot>,
            secret_names: Some(vec!["GEMINI_API_KEY".to_string()]),
            mcp_servers: Some(2),
            memory: MemorySnapshot {
                db_path: format!("/tmp/personas/{name}/memory.sqlite"),
                db_bytes: Some(4096),
                journal_rows: None,
                oldest_journal_day: None,
                drawer_counts: None,
                kb_notes: None,
                kb_links: None,
                embedding: None::<MemoryEmbedding>,
                indexed_in_space: None,
                indexed_total: None,
            },
            completeness: PersonaCompleteness {
                persona: name.to_string(),
                complete: true,
                requirements: Vec::new(),
                resume_at: WizardStep::Done,
            },
            config_sources: None::<ConfigSources>,
        }
    }

    fn host(personas: Vec<PersonaSnapshot>) -> HostSnapshot {
        HostSnapshot {
            version: "1.1.562".to_string(),
            service_active: Some(true),
            update_channel: "preview".to_string(),
            default_persona: personas.first().map(|p| p.name.clone()).unwrap_or_default(),
            personas_dir: "/tmp/personas".to_string(),
            personas,
        }
    }

    // --- canSetRelease ---------------------------------------------------

    #[test]
    fn the_release_ring_is_settable_unless_a_persona_is_selected_for_the_run() {
        assert!(can_set_release(None));
        assert!(can_set_release(Some("")));
        assert!(can_set_release(Some("   ")));
        assert!(!can_set_release(Some("alice")));
        assert!(!can_set_release(Some(" alice ")));
    }

    // --- chat banner -----------------------------------------------------

    #[test]
    fn the_chat_banner_names_the_ring_and_the_default_phantoms_autostart_mode() {
        let mut a = persona("alice");
        a.is_default = true;
        a.autostart = true;
        a.autostart_mode = "boot".to_string();
        let h = host(vec![a]);
        let status = chat_status(h.personas.first(), &h);
        assert_eq!(status.status, "channel: preview · autostart: boot");
        assert_eq!(status.color, None);
    }

    #[test]
    fn an_off_default_phantom_is_loud() {
        let mut a = persona("alice");
        a.is_default = true;
        a.autostart = false;
        let h = host(vec![a]);
        let status = chat_status(h.personas.first(), &h);
        assert_eq!(status.status, "channel: preview · autostart: off");
        assert_eq!(status.color, Some(COLOR_BAD));
    }

    #[test]
    fn a_non_default_phantom_reads_on_or_off_and_is_never_loud() {
        let mut b = persona("bob");
        b.autostart = true;
        let h = host(vec![persona("alice"), b]);
        let status = chat_status(h.personas.get(1), &h);
        assert_eq!(status.status, "channel: preview · autostart: on");
        assert_eq!(status.color, None);

        let mut c = persona("carol");
        c.autostart = false;
        let h = host(vec![persona("alice"), c]);
        let status = chat_status(h.personas.get(1), &h);
        assert_eq!(status.status, "channel: preview · autostart: off");
        assert_eq!(status.color, None, "only the default phantom goes red");
    }

    #[test]
    fn with_no_open_session_the_banner_carries_the_ring_alone() {
        let h = host(vec![persona("alice")]);
        let status = chat_status(None, &h);
        assert_eq!(status.status, "channel: preview");
        assert_eq!(status.color, None);
    }

    // --- dashboard -------------------------------------------------------

    #[test]
    fn the_dashboard_row_takes_the_resolved_harness_or_the_chain_head() {
        let mut a = persona("alice");
        a.chain = vec!["claude".to_string(), "pi".to_string()];
        a.resolved_harness = Some(ResolvedHarness {
            id: "pi".to_string(),
            path: "/usr/bin/pi".to_string(),
        });
        a.mcp_servers = None;
        let row = dashboard_persona(&a);
        assert_eq!(row.brain.as_deref(), Some("pi"));
        assert_eq!(row.channels, vec!["cli only".to_string()]);
        assert_eq!(row.memory_db_bytes, Some(4096));
        assert!(row.complete);

        let mut b = persona("bob");
        b.chain = vec!["claude".to_string()];
        let row = dashboard_persona(&b);
        assert_eq!(row.brain.as_deref(), Some("claude"), "chain[0] fallback");

        let c = persona("carol");
        let row = dashboard_persona(&c);
        assert_eq!(row.brain, None, "empty chain renders as a dash");
    }

    #[test]
    fn the_dashboard_host_maps_every_persona_and_keeps_the_host_fields() {
        let a = persona("alice");
        let b = persona("bob");
        let h = host(vec![a, b]);
        let view = dashboard_host(&h);
        assert_eq!(view.version, "1.1.562");
        assert_eq!(view.service_active, Some(true));
        assert_eq!(view.update_channel, "preview");
        assert_eq!(view.default_persona, "alice");
        assert_eq!(view.personas_dir, "/tmp/personas");
        assert_eq!(view.personas.len(), 2);
        assert_eq!(view.personas[0].name, "alice");
        assert_eq!(view.personas[1].name, "bob");
    }

    // --- configure -------------------------------------------------------

    #[test]
    fn the_configure_snapshot_carries_the_host_props_and_the_persona_fields() {
        let mut a = persona("alice");
        a.is_default = true;
        a.autostart = true;
        a.autostart_mode = "boot".to_string();
        a.brain_configured = true;
        a.resolved_harness = Some(ResolvedHarness {
            id: "claude".to_string(),
            path: "/usr/bin/claude".to_string(),
        });
        let h = host(vec![a, persona("bob")]);

        let snap = configure_snapshot(&h.personas[0], &h, true);
        assert_eq!(snap.name, "alice");
        assert!(snap.is_default);
        assert!(snap.autostart);
        assert_eq!(snap.autostart_mode.as_deref(), Some("boot"));
        assert!(snap.complete);
        assert_eq!(snap.release_channel, "preview");
        assert!(
            snap.can_set_default,
            "two phantoms: the default is settable"
        );
        assert!(snap.can_set_release);
        assert!(!snap.identity_missing);
        assert!(snap.brain_configured);
        assert_eq!(snap.resolved_harness.as_deref(), Some("claude"));
        assert_eq!(snap.mcp_servers, Some(2));
    }

    #[test]
    fn a_single_phantom_host_cannot_change_its_default() {
        let h = host(vec![persona("alice")]);
        let snap = configure_snapshot(&h.personas[0], &h, true);
        assert!(
            !snap.can_set_default,
            "the only phantom on a host is already the default"
        );
    }

    #[test]
    fn the_release_gate_is_carried_through_unchanged() {
        let h = host(vec![persona("alice")]);
        assert!(!configure_snapshot(&h.personas[0], &h, false).can_set_release);
    }

    #[test]
    fn a_missing_soul_or_identity_file_marks_identity_required() {
        let mut a = persona("alice");
        a.identity.files[1].present = false; // IDENTITY.md
        let h = host(vec![a]);
        assert!(configure_snapshot(&h.personas[0], &h, true).identity_missing);
    }

    #[test]
    fn a_missing_optional_agents_file_does_not_mark_identity_required() {
        let mut a = persona("alice");
        a.identity.files.push(IdentityFile {
            name: "AGENTS.md".to_string(),
            path: "/tmp/personas/alice/AGENTS.md".to_string(),
            present: false,
        });
        let h = host(vec![a]);
        assert!(!configure_snapshot(&h.personas[0], &h, true).identity_missing);
    }

    #[test]
    fn an_empty_autostart_mode_reads_as_absent_so_the_screen_defaults_to_login() {
        let mut a = persona("alice");
        a.autostart_mode = String::new();
        let h = host(vec![a]);
        let snap = configure_snapshot(&h.personas[0], &h, true);
        assert_eq!(snap.autostart_mode, None);
    }

    #[test]
    fn config_sources_and_the_embedding_never_leak_into_the_configure_snapshot() {
        // The settings screen reads the live `/status` rows, not config
        // sources: an inherited field must not change the snapshot's shape.
        let mut a = persona("alice");
        a.config_sources = Some(ConfigSources {
            brain: ConfigSource::Default,
            channels: ConfigSource::Default,
            embeddings: ConfigSource::Default,
            voice: ConfigSource::Default,
        });
        let h = host(vec![a]);
        let snap = configure_snapshot(&h.personas[0], &h, true);
        assert!(!snap.brain_configured);
        assert_eq!(snap.resolved_harness, None);
    }

    // --- keys ------------------------------------------------------------

    #[test]
    fn the_keys_snapshot_maps_the_channel_voice_and_embedding_fields() {
        let mut a = persona("alice");
        a.channels = vec!["telegram".to_string()];
        a.native_keys = vec![NativeKey {
            id: "native".to_string(),
            name: "PHANTOMBOT_PI_API_KEY".to_string(),
        }];
        a.voice_provider = Some("openai-compatible".to_string());
        a.voice_key_env = Some("PHANTOMBOT_VOICE_KEY".to_string());
        a.memory.embedding = Some(MemoryEmbedding {
            provider: "gemini".to_string(),
            model: "gemini-embedding-001".to_string(),
            dimensions: 768,
            fingerprint: "fp".to_string(),
        });

        let snap = keys_snapshot(&a);
        assert_eq!(snap.name, "alice");
        assert_eq!(snap.channels, vec!["telegram".to_string()]);
        assert_eq!(
            snap.native_keys,
            vec![KeysNativeKey {
                id: "native".to_string(),
                name: "PHANTOMBOT_PI_API_KEY".to_string(),
            }]
        );
        assert_eq!(snap.embedding_provider.as_deref(), Some("gemini"));
        assert_eq!(snap.voice_provider.as_deref(), Some("openai-compatible"));
        assert_eq!(snap.voice_key_env.as_deref(), Some("PHANTOMBOT_VOICE_KEY"));
        assert_eq!(snap.secret_names, vec!["GEMINI_API_KEY".to_string()]);
    }

    #[test]
    fn missing_secret_names_read_as_no_stored_secrets() {
        let mut a = persona("alice");
        a.secret_names = None;
        let snap = keys_snapshot(&a);
        assert!(snap.secret_names.is_empty());
    }

    // --- system ----------------------------------------------------------

    #[test]
    fn the_system_host_snapshot_carries_the_service_state_and_each_memory_db() {
        let mut a = persona("alice");
        a.is_default = true;
        a.autostart = true;
        let h = host(vec![a, persona("bob")]);
        let snap = system_host_snapshot(&h);
        assert_eq!(snap.service_active, Some(true));
        assert_eq!(snap.personas.len(), 2);
        assert_eq!(snap.personas[0].name, "alice");
        assert!(snap.personas[0].is_default);
        assert!(snap.personas[0].autostart);
        assert_eq!(
            snap.personas[0].memory_db_path,
            "/tmp/personas/alice/memory.sqlite"
        );
        assert_eq!(
            snap.personas[1].memory_db_path,
            "/tmp/personas/bob/memory.sqlite"
        );
    }

    #[test]
    fn an_unknown_service_state_stays_unknown() {
        let mut h = host(vec![persona("alice")]);
        h.service_active = None;
        assert_eq!(system_host_snapshot(&h).service_active, None);
    }
}
