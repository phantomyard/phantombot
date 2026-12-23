//! Native-harness API-key resolution and one-time COPY from the legacy host
//! auth store into the persona vault (`src/lib/nativeKeyCopy.ts`).
//!
//! The defect this closes (2026-09-13, Atlas): the upgrade mapped legacy `pi`
//! slots to native WITHOUT first copying their API key anywhere. Native kept
//! working only through the key living in the user's own `~/.pi/agent/auth.json`
//! — so the day the user deleted `~/.pi`, both native harnesses died while
//! doctor kept reporting "ok". That dependency is forbidden twice over:
//!
//!   1. RUNTIME — native never reads the host auth store (see
//!      `turn/native_agent_dir.rs`); the key travels per-turn from the vault
//!      via the provider's native env var (never on argv).
//!   2. MIGRATION — before anything depends on native, the key is COPIED into
//!      the persona vault from the legacy sources, and only sources. This
//!      module owns that copy: startup (`run.ts`) and `phantombot doctor` both
//!      call it, idempotently, for every native slot in every served chain.
//!
//! Copy order per missing slot (first win):
//!   a. the vault row already holds the secret            -> stored (no write)
//!   b. the host's legacy `~/.pi/agent/auth.json` holds an
//!      api_key for the slot's provider                    -> copy (the ONE
//!      sanctioned read of that file; it is the key's
//!      only pre-native home)
//!   c. the vault's OPENROUTER_API_KEY row, when the slot's
//!      provider is openrouter (a pre-native host often
//!      keyed that row for other tooling)                  -> copy
//!   d. a SIBLING native slot of the same persona whose
//!      provider matches and whose key resolves            -> copy (a
//!      native-native chain shares one provider key)
//!
//! A slot that resolves from none of these is REPORTED, never invented: doctor
//! turns it into a FAIL naming the secret, `doctor --fix` asks the operator
//! once, and a native turn fails with an error that names the exact fix.
//!
//! Vault access is a seam ([`NativeKeyVault`]) so doctor can pass a
//! read-only-constructing opener and tests a map-backed fake. Rust never
//! generates an identity or a vault it did not find on disk: the opener here
//! is [`open_existing_persona_vault`].

use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{Harnesses, PiRouting};
use crate::js;
use crate::paths;
use crate::turn::chain::native_api_key_name_for_harnesses;
use crate::vault::identity;
use crate::vault::store::{self, Vault};

/// The vault secret the embedded engine reads this slot's key from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSlotKey {
    /// Chain id (native, pi-primary, pi-fallback, ...).
    pub id: String,
    pub secret_name: String,
    /// The configured provider (`None` = no routing).
    pub provider: Option<String>,
}

/// Where a slot's key came from — or that it is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeKeySource {
    Stored,
    AuthStore,
    OpenRouterRow,
    Sibling,
    Missing,
}

impl NativeKeySource {
    pub fn as_str(self) -> &'static str {
        match self {
            NativeKeySource::Stored => "stored",
            NativeKeySource::AuthStore => "auth-store",
            NativeKeySource::OpenRouterRow => "openrouter-row",
            NativeKeySource::Sibling => "sibling",
            NativeKeySource::Missing => "missing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeKeyStatus {
    pub id: String,
    pub secret_name: String,
    pub provider: Option<String>,
    pub source: NativeKeySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopiedKey {
    pub id: String,
    pub secret_name: String,
    pub from: NativeKeySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeKeyCopyResult {
    pub slots: Vec<NativeKeyStatus>,
    /// Slots this call WROTE a new vault row for (would-be under `dry_run`).
    pub copied: Vec<CopiedKey>,
    /// Slots with no resolvable key after the copy pass.
    pub still_missing: Vec<NativeKeyStatus>,
}

/// Vault seam — the copy pass reads and writes the persona's encrypted vault.
pub trait NativeKeyVault {
    fn get(&self, name: &str) -> Option<String>;
    fn set(&mut self, name: &str, value: &str);
}

/// `Config::personasDir` layout: `<personasDir>/<persona>`.
pub fn persona_dir(personas_dir: &Path, persona: &str) -> PathBuf {
    personas_dir.join(persona)
}

/// Open a persona's vault ONLY if it already exists — never provision.
///
/// `openPersonaVault` in TS GENERATES an identity for a persona that has none.
/// An inspection must not do that (doctor's "never provisions a persona it
/// only inspected" invariant), so this is the read-only-constructing opener:
/// no vault file or no identity -> `None`, and the audit reports from the
/// legacy auth store only.
pub fn open_existing_persona_vault(persona_dir: &Path) -> Option<Vault> {
    if !store::vault_path(persona_dir).exists() {
        return None;
    }
    let secret = identity::read_secret(persona_dir)?;
    Vault::open_existing(persona_dir, &secret).ok()
}

impl NativeKeyVault for Vault {
    fn get(&self, name: &str) -> Option<String> {
        // A row that fails to decrypt is not a value (doctor reports it as
        // missing, same as an unreadable entry).
        Vault::get(self, name).ok().flatten().and_then(|r| r.ok())
    }

    fn set(&mut self, name: &str, value: &str) {
        let _ = Vault::set(self, name, value);
    }
}

/// The persona's own chain when it has a non-empty one, else the host chain —
/// the SAME resolution `harnessChainIds` uses, so the audit covers exactly
/// what turns run.
fn harness_chain_ids<'a>(harnesses: &'a Harnesses, persona: Option<&str>) -> &'a [String] {
    let own = persona
        .and_then(|p| harnesses.personas.as_ref()?.get(p))
        .filter(|chain| !chain.is_empty());
    own.map(Vec::as_slice).unwrap_or(&harnesses.chain)
}

/// Every native slot the given persona (or the host chain) can run, with the
/// secret name the turn actually reads — the SAME resolution
/// `nativeApiKeyNameFor` uses, so doctor and the Vault screen can never
/// disagree with the runtime.
pub fn native_slots_for(harnesses: &Harnesses, persona: Option<&str>) -> Vec<NativeSlotKey> {
    let mut out: Vec<NativeSlotKey> = Vec::new();
    for id in harness_chain_ids(harnesses, persona) {
        let Some(secret_name) = native_api_key_name_for_harnesses(harnesses, id) else {
            continue;
        };
        let routing: Option<&PiRouting> = match harnesses.instances.as_ref().and_then(|i| i.get(id))
        {
            Some(instance) => instance.routing.as_ref(),
            None => harnesses.pi.routing.as_ref(),
        };
        let provider = routing
            .and_then(|r| r.provider.as_deref())
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string);
        // `routing?.provider || undefined`: an empty string is no provider.
        let provider = routing
            .and_then(|r| r.provider.clone())
            .filter(|p| !p.is_empty())
            .or(provider);
        let slot = NativeSlotKey {
            id: id.clone(),
            secret_name: secret_name.clone(),
            provider,
        };
        // One entry per secret name (a Map in TS): first position wins, a
        // later id resolving to the same secret overwrites the entry.
        match out.iter_mut().find(|s| s.secret_name == secret_name) {
            Some(existing) => *existing = slot,
            None => out.push(slot),
        }
    }
    out
}

/// `piAuthJsonPath`: where a host pi keeps its logins.
fn pi_auth_json_path(home: &Path) -> PathBuf {
    home.join(".pi").join("agent").join("auth.json")
}

/// Read an api_key entry for `provider` out of a pi auth.json
/// (`{ "<provider>": { "type": "api_key", "key": "…" } }`). OAuth entries are
/// NOT api keys — pi cannot thread one onto `--api-key`, so they don't count.
pub fn read_auth_store_key(auth_path: &Path, provider: &str) -> Option<String> {
    if provider.is_empty() || !auth_path.exists() {
        return None;
    }
    let raw = fs::read_to_string(auth_path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let entry = parsed.as_object()?.get(provider)?.as_object()?;
    if entry.get("type")?.as_str()? != "api_key" {
        return None;
    }
    let key = entry.get("key")?.as_str()?;
    let trimmed = js::trim(key);
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub struct CopyNativeKeysInput<'a> {
    pub harnesses: &'a Harnesses,
    /// Persona whose chains to audit; `None` = the host's own chain.
    pub persona: Option<&'a str>,
    /// Vault access (the persona's real vault, or a test fake).
    pub vault: Option<&'a mut dyn NativeKeyVault>,
    /// The legacy host auth store to copy FROM. Defaults to the real
    /// `~/.pi/agent/auth.json`; tests point this at a fixture.
    pub auth_path: Option<&'a Path>,
    /// Resolve sources WITHOUT writing (doctor `--no-repair`'s audit):
    /// `copied` is still reported as the source that WOULD be used, but no
    /// vault row is set.
    pub dry_run: bool,
}

/// The full copy pass for one persona's native slots. Idempotent: a second
/// run finds every slot `stored` and copies nothing. Never panics — a missing
/// or unreadable vault or auth store degrades to `missing` (doctor reports
/// it; a turn fails with the actionable error) rather than taking down
/// startup.
pub fn copy_native_keys(input: CopyNativeKeysInput<'_>) -> NativeKeyCopyResult {
    let slots = native_slots_for(input.harnesses, input.persona);
    let auth_path = input
        .auth_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| pi_auth_json_path(&paths::home()));

    let mut vault = input.vault;
    let mut copied: Vec<CopiedKey> = Vec::new();
    let mut statuses: Vec<NativeKeyStatus> = Vec::new();
    // The key each resolved slot holds — written OR, under dry_run, would-be.
    // Sibling lookup reads this, never the vault: a dry run writes nothing, so
    // re-reading the vault would report a slot --fix WOULD fill as missing.
    let mut values: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    // First sweep: what already resolves (stored rows, incl. sibling keys).
    for slot in slots {
        let stored = vault
            .as_deref()
            .and_then(|v| v.get(&slot.secret_name))
            .map(|s| js::trim(&s).to_string())
            .filter(|s| !s.is_empty());
        let source = if stored.is_some() {
            if let Some(v) = stored.clone() {
                values.insert(slot.secret_name.clone(), v);
            }
            NativeKeySource::Stored
        } else {
            NativeKeySource::Missing
        };
        statuses.push(NativeKeyStatus {
            id: slot.id,
            secret_name: slot.secret_name,
            provider: slot.provider,
            source,
        });
    }

    // Second sweep: fill the gaps from the sanctioned sources.
    for i in 0..statuses.len() {
        if statuses[i].source != NativeKeySource::Missing {
            continue;
        }
        let provider = match statuses[i].provider.as_deref() {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => continue,
        };
        if vault.is_none() && !input.dry_run {
            continue;
        }

        let mut resolved: Option<(NativeKeySource, String)> = None;

        // (b) legacy host auth store — the key's only pre-native home.
        if let Some(key) = read_auth_store_key(&auth_path, &provider) {
            resolved = Some((NativeKeySource::AuthStore, key));
        }

        // (c) an OPENROUTER_API_KEY vault row for an openrouter slot.
        if resolved.is_none() && provider == "openrouter" {
            let row = vault
                .as_deref()
                .and_then(|v| v.get("OPENROUTER_API_KEY"))
                .map(|s| js::trim(&s).to_string())
                .filter(|s| !s.is_empty());
            if let Some(row) = row {
                resolved = Some((NativeKeySource::OpenRouterRow, row));
            }
        }

        // (d) a sibling native slot with the same provider whose key resolves.
        if resolved.is_none() {
            let secret_name = statuses[i].secret_name.clone();
            let sibling_key = statuses
                .iter()
                .find(|s| {
                    s.secret_name != secret_name
                        && s.provider.as_deref() == Some(provider.as_str())
                        && values.contains_key(&s.secret_name)
                })
                .and_then(|s| values.get(&s.secret_name).cloned());
            if let Some(key) = sibling_key {
                resolved = Some((NativeKeySource::Sibling, key));
            }
        }

        if let Some((from, key)) = resolved {
            if !input.dry_run {
                if let Some(v) = vault.as_deref_mut() {
                    v.set(&statuses[i].secret_name, &key);
                }
            }
            values.insert(statuses[i].secret_name.clone(), key);
            statuses[i].source = from;
            copied.push(CopiedKey {
                id: statuses[i].id.clone(),
                secret_name: statuses[i].secret_name.clone(),
                from,
            });
        }
    }

    let still_missing = statuses
        .iter()
        .filter(|s| s.source == NativeKeySource::Missing)
        .cloned()
        .collect();
    NativeKeyCopyResult {
        slots: statuses,
        copied,
        still_missing,
    }
}

pub struct ServedPersonaKeyAudit {
    pub persona: String,
    pub result: NativeKeyCopyResult,
}

/// The startup pass: run the copy for EVERY served persona, so a host that
/// upgrades and never runs doctor still serves. A persona without a chain
/// override audits the host chain (the same resolution turns use). Best-effort
/// per persona — one unreadable persona must not stop the others. Returns one
/// entry per audited persona that HAS native slots (for logging).
pub fn copy_native_keys_for_served_personas(
    harnesses: &Harnesses,
    personas: &[String],
    personas_dir: &Path,
    auth_path: Option<&Path>,
) -> Vec<ServedPersonaKeyAudit> {
    let mut out = Vec::new();
    for persona in personas {
        if native_slots_for(harnesses, Some(persona)).is_empty() {
            continue;
        }
        let mut vault = open_existing_persona_vault(&persona_dir(personas_dir, persona));
        let result = copy_native_keys(CopyNativeKeysInput {
            harnesses,
            persona: Some(persona),
            vault: vault.as_mut().map(|v| v as &mut dyn NativeKeyVault),
            auth_path,
            dry_run: false,
        });
        out.push(ServedPersonaKeyAudit {
            persona: persona.clone(),
            result,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ClaudeHarness, HarnessInstance, PiHarness};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn tmpdir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("pb-native-key-copy-{}-{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[derive(Default)]
    struct MapVault {
        rows: BTreeMap<String, String>,
        writes: Vec<(String, String)>,
    }

    impl MapVault {
        fn with(rows: &[(&str, &str)]) -> Self {
            MapVault {
                rows: rows
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                writes: Vec::new(),
            }
        }
    }

    impl NativeKeyVault for MapVault {
        fn get(&self, name: &str) -> Option<String> {
            self.rows.get(name).cloned()
        }
        fn set(&mut self, name: &str, value: &str) {
            self.rows.insert(name.to_string(), value.to_string());
            self.writes.push((name.to_string(), value.to_string()));
        }
    }

    fn routing(provider: Option<&str>) -> Option<PiRouting> {
        provider.map(|p| PiRouting {
            provider: Some(p.to_string()),
            ..Default::default()
        })
    }

    fn instance(kind: &str, provider: Option<&str>) -> HarnessInstance {
        HarnessInstance {
            kind: kind.to_string(),
            bin: "pi".to_string(),
            routing: routing(provider),
            max_old_space_mb: None,
        }
    }

    fn harnesses(
        chain: &[&str],
        personas: &[(&str, &[&str])],
        instances: &[(&str, &str, Option<&str>)],
        global_provider: Option<&str>,
    ) -> Harnesses {
        let instances: BTreeMap<String, HarnessInstance> = instances
            .iter()
            .map(|(id, kind, prov)| (id.to_string(), instance(kind, *prov)))
            .collect();
        let personas: Option<BTreeMap<String, Vec<String>>> = if personas.is_empty() {
            None
        } else {
            Some(
                personas
                    .iter()
                    .map(|(p, c)| (p.to_string(), c.iter().map(|s| s.to_string()).collect()))
                    .collect(),
            )
        };
        Harnesses {
            chain: chain.iter().map(|s| s.to_string()).collect(),
            personas,
            own_bins: None,
            instances: if instances.is_empty() {
                None
            } else {
                Some(instances)
            },
            claude: ClaudeHarness {
                bin: "claude".to_string(),
                model: String::new(),
                fallback_model: String::new(),
            },
            pi: PiHarness {
                routing: routing(global_provider),
                ..Default::default()
            },
            codex: None,
        }
    }

    fn write_auth(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("auth.json");
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn slots_cover_only_native_ids_with_their_secret_names() {
        let h = harnesses(
            &["claude", "native", "pi-primary", "old", "weird"],
            &[],
            &[("pi-primary", "native", Some("openrouter"))],
            Some("anthropic"),
        );
        let slots = native_slots_for(&h, None);
        assert_eq!(
            slots,
            vec![
                NativeSlotKey {
                    id: "native".into(),
                    secret_name: "PHANTOMBOT_PI_API_KEY".into(),
                    // global pi.routing.provider fallback for unnamed ids
                    provider: Some("anthropic".into()),
                },
                NativeSlotKey {
                    id: "pi-primary".into(),
                    secret_name: "PHANTOMBOT_PI_API_KEY_PI_PRIMARY".into(),
                    provider: Some("openrouter".into()),
                },
            ]
        );
    }

    #[test]
    fn slots_use_persona_override_chain_and_ignore_empty_override() {
        let h = harnesses(
            &["native"],
            &[("kai", &["pi-primary"]), ("empty", &[])],
            &[("pi-primary", "native", Some("openrouter"))],
            None,
        );
        let kai = native_slots_for(&h, Some("kai"));
        assert_eq!(kai.len(), 1);
        assert_eq!(kai[0].id, "pi-primary");
        // Empty persona chain falls back to the host chain (TS `length > 0`).
        let empty = native_slots_for(&h, Some("empty"));
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].id, "native");
    }

    #[test]
    fn slots_dedupe_by_secret_name_keeping_first_position() {
        let h = harnesses(&["native", "native"], &[], &[], None);
        let slots = native_slots_for(&h, None);
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].id, "native");
        // Unset provider stays None; an empty-string provider is no provider.
        assert_eq!(slots[0].provider, None);
        let h2 = harnesses(&["native"], &[], &[], Some(""));
        assert_eq!(native_slots_for(&h2, None)[0].provider, None);
    }

    #[test]
    fn read_auth_store_key_reads_only_api_key_entries_trimmed() {
        let dir = tmpdir();
        let path = write_auth(
            &dir,
            r#"{"openrouter":{"type":"api_key","key":"  sk-or-1  "},"anthropic":{"type":"oauth","key":"tok"},"broken":"x"}"#,
        );
        assert_eq!(
            read_auth_store_key(&path, "openrouter").as_deref(),
            Some("sk-or-1")
        );
        // OAuth is not an api key; non-object entries are ignored.
        assert_eq!(read_auth_store_key(&path, "anthropic"), None);
        assert_eq!(read_auth_store_key(&path, "broken"), None);
        assert_eq!(read_auth_store_key(&path, "missing"), None);
        assert_eq!(read_auth_store_key(&path, ""), None);
        // Blank key counts as absent.
        let blank = write_auth(&dir, r#"{"openrouter":{"type":"api_key","key":"   "}}"#);
        assert_eq!(read_auth_store_key(&blank, "openrouter"), None);
        // Array root is rejected.
        let arr = write_auth(&dir, r#"[{"type":"api_key","key":"k"}]"#);
        assert_eq!(read_auth_store_key(&arr, "0"), None);
        // Missing file.
        assert_eq!(
            read_auth_store_key(&dir.join("nope.json"), "openrouter"),
            None
        );
    }

    #[test]
    fn stored_rows_are_not_rewritten() {
        let dir = tmpdir();
        let auth = write_auth(&dir, "{}");
        let h = harnesses(&["native"], &[], &[], Some("openrouter"));
        let mut vault = MapVault::with(&[("PHANTOMBOT_PI_API_KEY", " stored ")]);

        let result = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault),
            auth_path: Some(&auth),
            dry_run: false,
        });
        assert_eq!(result.slots.len(), 1);
        assert_eq!(result.slots[0].source, NativeKeySource::Stored);
        assert!(result.copied.is_empty());
        assert!(result.still_missing.is_empty());
        assert!(vault.writes.is_empty());
    }

    #[test]
    fn copies_from_auth_store_then_second_run_is_stored_only() {
        let dir = tmpdir();
        let auth = write_auth(&dir, r#"{"openrouter":{"type":"api_key","key":"sk-or-x"}}"#);
        let h = harnesses(&["native"], &[], &[], Some("openrouter"));
        let mut vault = MapVault::default();

        let first = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault),
            auth_path: Some(&auth),
            dry_run: false,
        });
        assert_eq!(first.slots[0].source, NativeKeySource::AuthStore);
        assert_eq!(
            first.copied,
            vec![CopiedKey {
                id: "native".into(),
                secret_name: "PHANTOMBOT_PI_API_KEY".into(),
                from: NativeKeySource::AuthStore,
            }]
        );
        assert_eq!(
            vault.rows.get("PHANTOMBOT_PI_API_KEY").map(String::as_str),
            Some("sk-or-x")
        );

        let second = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault),
            auth_path: Some(&auth),
            dry_run: false,
        });
        assert_eq!(second.slots[0].source, NativeKeySource::Stored);
        assert!(second.copied.is_empty());
        assert_eq!(vault.writes.len(), 1);
    }

    #[test]
    fn openrouter_row_beats_sibling_and_auth_store_beats_both() {
        let dir = tmpdir();
        let h = harnesses(
            &["native", "pi-primary"],
            &[],
            &[("pi-primary", "native", Some("openrouter"))],
            Some("openrouter"),
        );

        // No auth store entry: the OPENROUTER_API_KEY row fills BOTH slots —
        // the first from the row, the second falls to the sibling rule.
        let auth_empty = write_auth(&dir, "{}");
        let mut vault = MapVault::with(&[("OPENROUTER_API_KEY", "sk-row")]);
        let r = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault),
            auth_path: Some(&auth_empty),
            dry_run: false,
        });
        assert_eq!(r.slots[0].source, NativeKeySource::OpenRouterRow);
        assert_eq!(r.slots[1].source, NativeKeySource::OpenRouterRow);
        assert_eq!(r.still_missing.len(), 0);
        // Second run: every slot already holds its row.
        let mut vault2 = MapVault::with(&[
            ("OPENROUTER_API_KEY", "sk-row"),
            ("PHANTOMBOT_PI_API_KEY", "sk-row"),
            ("PHANTOMBOT_PI_API_KEY_PI_PRIMARY", "sk-row"),
        ]);
        let r2 = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault2),
            auth_path: Some(&auth_empty),
            dry_run: false,
        });
        assert!(r2.still_missing.is_empty());
        assert!(r2.slots.iter().all(|s| s.source == NativeKeySource::Stored));

        // With an auth store entry, that beats the row for both.
        let auth = write_auth(&dir, r#"{"openrouter":{"type":"api_key","key":"sk-auth"}}"#);
        // Auth store beats a stored openrouter row for the first slot, and a
        // still-empty second slot also resolves from the auth store.
        let mut vault3 = MapVault::with(&[("OPENROUTER_API_KEY", "sk-row")]);
        let r3 = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault3),
            auth_path: Some(&auth),
            dry_run: false,
        });
        assert_eq!(r3.slots[0].source, NativeKeySource::AuthStore);
        assert_eq!(r3.slots[1].source, NativeKeySource::AuthStore);
        assert_eq!(
            vault3.rows.get("PHANTOMBOT_PI_API_KEY").map(String::as_str),
            Some("sk-auth")
        );
    }

    #[test]
    fn sibling_shares_one_provider_key() {
        let dir = tmpdir();
        let auth = write_auth(&dir, r#"{"openrouter":{"type":"api_key","key":"sk-sib"}}"#);
        let h = harnesses(
            &["native", "pi-primary", "pi-fallback", "pi-other"],
            &[],
            &[
                ("pi-primary", "native", Some("openrouter")),
                ("pi-fallback", "native", None),
                ("pi-other", "native", Some("anthropic")),
            ],
            Some("openrouter"),
        );
        // pi-fallback has no routing of its own and there is no global
        // provider for instances: use pi-primary's provider to prove sibling.
        let mut h = h;
        h.instances
            .as_mut()
            .unwrap()
            .get_mut("pi-fallback")
            .unwrap()
            .routing = routing(Some("openrouter"));
        let mut vault = MapVault::default();
        let r = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault),
            auth_path: Some(&auth),
            dry_run: false,
        });
        let sources: Vec<(&str, NativeKeySource)> =
            r.slots.iter().map(|s| (s.id.as_str(), s.source)).collect();
        assert_eq!(
            sources,
            vec![
                ("native", NativeKeySource::AuthStore),
                ("pi-primary", NativeKeySource::AuthStore),
                ("pi-fallback", NativeKeySource::AuthStore),
                ("pi-other", NativeKeySource::Missing),
            ]
        );
        assert_eq!(r.still_missing.len(), 1);
        assert_eq!(
            r.still_missing[0].secret_name,
            "PHANTOMBOT_PI_API_KEY_PI_OTHER"
        );
    }

    #[test]
    fn sibling_rule_without_auth_store_key() {
        // Auth store absent, openrouter row absent, but a stored sibling key
        // satisfies the second slot.
        let dir = tmpdir();
        let auth = write_auth(&dir, "{}");
        let h = harnesses(
            &["native", "pi-primary"],
            &[],
            &[("pi-primary", "native", Some("openrouter"))],
            Some("openrouter"),
        );
        let mut vault = MapVault::with(&[("PHANTOMBOT_PI_API_KEY", "sk-native")]);
        let r = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault),
            auth_path: Some(&auth),
            dry_run: false,
        });
        assert_eq!(r.slots[0].source, NativeKeySource::Stored);
        assert_eq!(r.slots[1].source, NativeKeySource::Sibling);
        assert_eq!(
            vault
                .rows
                .get("PHANTOMBOT_PI_API_KEY_PI_PRIMARY")
                .map(String::as_str),
            Some("sk-native")
        );
    }

    #[test]
    fn dry_run_reports_without_writing_and_feeds_siblings() {
        let dir = tmpdir();
        let auth = write_auth(&dir, r#"{"openrouter":{"type":"api_key","key":"sk-dry"}}"#);
        let h = harnesses(
            &["native", "pi-primary"],
            &[],
            &[("pi-primary", "native", Some("openrouter"))],
            Some("openrouter"),
        );
        let mut vault = MapVault::default();
        let r = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault),
            auth_path: Some(&auth),
            dry_run: true,
        });
        assert!(vault.writes.is_empty());
        assert!(vault.rows.is_empty());
        assert_eq!(r.slots[0].source, NativeKeySource::AuthStore);
        assert_eq!(r.slots[1].source, NativeKeySource::AuthStore);
        assert_eq!(r.copied.len(), 2);
        assert!(r.still_missing.is_empty());

        // A dry run with no vault still reports what the auth store supplies.
        let r2 = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: None,
            auth_path: Some(&auth),
            dry_run: true,
        });
        assert_eq!(r2.slots[0].source, NativeKeySource::AuthStore);
        assert_eq!(r2.copied.len(), 2);
    }

    #[test]
    fn no_vault_and_no_dry_run_reports_everything_missing() {
        let dir = tmpdir();
        let auth = write_auth(&dir, r#"{"openrouter":{"type":"api_key","key":"sk-x"}}"#);
        let h = harnesses(&["native"], &[], &[], Some("openrouter"));
        let r = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: None,
            auth_path: Some(&auth),
            dry_run: false,
        });
        assert_eq!(r.slots[0].source, NativeKeySource::Missing);
        assert!(r.copied.is_empty());
        assert_eq!(r.still_missing.len(), 1);
    }

    #[test]
    fn openrouter_row_only_applies_to_the_openrouter_provider() {
        let dir = tmpdir();
        let auth = write_auth(&dir, "{}");
        let h = harnesses(&["native"], &[], &[], Some("anthropic"));
        let mut vault = MapVault::with(&[("OPENROUTER_API_KEY", "sk-row")]);
        let r = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault),
            auth_path: Some(&auth),
            dry_run: false,
        });
        assert_eq!(r.slots[0].source, NativeKeySource::Missing);
        assert!(vault.writes.is_empty());
    }

    #[test]
    fn slots_without_a_provider_are_never_copied() {
        let dir = tmpdir();
        let auth = write_auth(&dir, r#"{"openrouter":{"type":"api_key","key":"k"}}"#);
        let h = harnesses(&["native"], &[], &[], None);
        let mut vault = MapVault::default();
        let r = copy_native_keys(CopyNativeKeysInput {
            harnesses: &h,
            persona: None,
            vault: Some(&mut vault),
            auth_path: Some(&auth),
            dry_run: false,
        });
        assert_eq!(r.slots[0].source, NativeKeySource::Missing);
        assert!(vault.writes.is_empty());
    }

    #[test]
    fn served_persona_pass_skips_personas_with_no_native_slots() {
        let dir = tmpdir();
        let auth = write_auth(&dir, "{}");
        let h = harnesses(
            &["claude"],
            &[("kai", &["native"])],
            &[],
            Some("openrouter"),
        );
        let out = copy_native_keys_for_served_personas(
            &h,
            &["host-only".to_string(), "kai".to_string()],
            &dir,
            Some(&auth),
        );
        // host-only has no native slots (claude chain); kai does.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].persona, "kai");
        // No vault on disk -> nothing provisioned, slot reported missing.
        assert_eq!(out[0].result.slots.len(), 1);
        assert_eq!(out[0].result.slots[0].source, NativeKeySource::Missing);
        assert!(!store::vault_path(&persona_dir(&dir, "kai")).exists());
    }

    #[test]
    fn open_existing_persona_vault_never_provisions() {
        let dir = tmpdir();
        assert!(open_existing_persona_vault(&dir).is_none());
        // An identity without a vault is still None.
        fs::write(
            dir.join(identity::IDENTITY_FILE),
            format!(r#"{{"nsec":"{}"}}"#, "11".repeat(32)),
        )
        .unwrap();
        assert!(open_existing_persona_vault(&dir).is_none());
    }
}
