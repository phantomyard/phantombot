//! Self-provisioning of the capability-routing Pi extension
//! (`src/lib/piExtensionProvision.ts`).
//!
//! phantombot OWNS `<extensions>/capability-routing/` the way nginx owns
//! conf.d: the directory is overwritten from the binary's embedded assets on
//! every startup and repaired by `phantombot doctor`. The extension reads its
//! model config from the managed sibling `routing.json` baked here from
//! `[harnesses.pi.routing]` — never from env vars.
//!
//! Ported: `ensureRoutingExtension`, `removeRoutingExtension`,
//! `routingExtensionStatus`, `hasRoutableCapability`, `effectiveNativeRouting`,
//! `hostDesiredRouting` and `rosterLayers`. The wizard / doctor callers are R7.

use std::fs;
use std::path::{Path, PathBuf};

use crate::config::harness_reconcile::routing_is_configured;
use crate::config::pi_extension_assets::{PI_EXTENSION_ASSETS_HASH, PI_EXTENSION_FILES};
use crate::config::{Config, Harnesses, PiRouting};
use crate::js;
use crate::maintenance_heal::served_personas;
use crate::turn::native_agent_dir::{native_extensions_dir, resolve_native_data_home};

/// Marker file recording what we last stamped (drift detection for doctor).
pub const MARKER_FILE: &str = ".phantombot-managed";

/// Banner prepended to every stamped SOURCE file.
pub const MANAGED_NOTE: &str = "MANAGED BY PHANTOMBOT — DO NOT EDIT. Overwritten on startup; edit \
pi-extension/capability-routing/ in the phantombot repo instead.";

/// What happens to the managed dir for a given routing config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvisionAction {
    Created,
    Updated,
    Unchanged,
    Removed,
    Absent,
}

impl ProvisionAction {
    /// The TypeScript spelling (`"created"` …).
    pub fn as_str(self) -> &'static str {
        match self {
            ProvisionAction::Created => "created",
            ProvisionAction::Updated => "updated",
            ProvisionAction::Unchanged => "unchanged",
            ProvisionAction::Removed => "removed",
            ProvisionAction::Absent => "absent",
        }
    }
}

/// The models baked into `routing.json` (coding model deliberately excluded).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProvisionModels {
    pub primary_model: Option<String>,
    pub image_model: Option<String>,
}

/// Result of [`ensure_routing_extension`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionResult {
    pub dir: PathBuf,
    pub action: ProvisionAction,
    pub models: ProvisionModels,
    /// Relative paths of files we (re)wrote this run.
    pub wrote: Vec<String>,
    /// Relative paths of orphaned files we deleted this run.
    pub pruned: Vec<String>,
}

/// Result of [`remove_routing_extension`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveResult {
    pub removed: bool,
    pub dir: PathBuf,
}

/// Result of [`routing_extension_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionStatus {
    pub should_exist: bool,
    pub present: bool,
    pub drifted: bool,
    pub dir: PathBuf,
}

/// Trim; blank ⇒ `None`, mirroring the TS `clean()`.
fn clean(v: Option<&str>) -> Option<String> {
    let t = v?.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn extension_dir(agent_dir: Option<&Path>) -> PathBuf {
    let extensions = match agent_dir {
        Some(dir) => dir.join("extensions"),
        None => native_extensions_dir(&resolve_native_data_home(None)),
    };
    extensions.join("capability-routing")
}

/// Prepend the managed banner as a language-appropriate comment line.
fn with_managed_header(rel: &str, content: &str) -> String {
    if rel.ends_with(".md") {
        format!("<!-- {MANAGED_NOTE} -->\n{content}")
    } else {
        format!("// {MANAGED_NOTE}\n{content}")
    }
}

/// The extension earns its place on disk ONLY when an IMAGE model is
/// configured — that's what registers `look_at_image`, its sole tool.
pub fn has_routable_capability(routing: Option<&PiRouting>) -> bool {
    routing
        .and_then(|r| clean(r.image_model.as_deref()))
        .is_some()
}

/// Only the defined routing fields in a stable key order.
fn routing_models(routing: Option<&PiRouting>) -> ProvisionModels {
    let Some(r) = routing else {
        return ProvisionModels::default();
    };
    ProvisionModels {
        primary_model: clean(r.primary_model.as_deref()),
        image_model: clean(r.image_model.as_deref()),
    }
}

/// `JSON.stringify(models, null, 2)` with the TS key order (primary, image).
fn models_json(models: &ProvisionModels) -> String {
    let mut pairs: Vec<String> = Vec::new();
    if let Some(p) = &models.primary_model {
        pairs.push(format!("  \"primaryModel\": {}", json_str(p)));
    }
    if let Some(i) = &models.image_model {
        pairs.push(format!("  \"imageModel\": {}", json_str(i)));
    }
    if pairs.is_empty() {
        "{}".to_string()
    } else {
        format!("{{\n{}\n}}", pairs.join(",\n"))
    }
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// Build the full desired file set (relative path → content) for a routing
/// config: embedded source files with the managed header, `routing.json` and
/// the marker are generated by the writer.
fn desired_files(routing: Option<&PiRouting>) -> (Vec<(String, String)>, ProvisionModels) {
    let mut files: Vec<(String, String)> = PI_EXTENSION_FILES
        .iter()
        .map(|(rel, content)| ((*rel).to_string(), with_managed_header(rel, content)))
        .collect();
    let models = routing_models(routing);
    files.push(("routing.json".to_string(), models_json(&models)));
    (files, models)
}

/// Content for the marker file. The hash is what drift detection compares.
fn marker_content(stamped_at_ms: f64) -> String {
    let note = "Managed by phantombot. Re-stamped on startup and by `phantombot doctor`. \
Do not edit by hand.";
    format!(
        "{{\n  \"assetsHash\": {},\n  \"stampedAt\": {},\n  \"note\": {}\n}}",
        json_str(PI_EXTENSION_ASSETS_HASH),
        json_str(&js::iso(stamped_at_ms)),
        json_str(note)
    )
}

/// Parse the marker's recorded assets hash, or `None` if absent/garbled.
fn read_marker_hash(raw: Option<&str>) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(raw?).ok()?;
    parsed
        .get("assetsHash")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn read_if_exists(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok()
}

/// Recursively list every FILE under `dir` as a relative POSIX-style path.
fn list_files_recursive(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) {
        let abs = if rel.is_empty() {
            dir.to_path_buf()
        } else {
            dir.join(rel)
        };
        let Ok(entries) = fs::read_dir(&abs) else {
            return;
        };
        let mut names: Vec<(String, bool)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            names.push((name, is_dir));
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, is_dir) in names {
            let child_rel = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if is_dir {
                walk(dir, &child_rel, out);
            } else {
                out.push(child_rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out);
    out
}

/// Remove empty subdirectories under `root` (bottom-up). Leaves `root` itself.
fn prune_empty_dirs(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    for child in dirs {
        prune_empty_dirs(&child);
        let empty = fs::read_dir(&child)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false);
        if empty {
            let _ = fs::remove_dir_all(&child);
        }
    }
}

/// Remove the managed extension dir entirely. Idempotent.
pub fn remove_routing_extension(agent_dir: Option<&Path>) -> RemoveResult {
    let dir = extension_dir(agent_dir);
    if !dir.exists() {
        return RemoveResult {
            removed: false,
            dir,
        };
    }
    let _ = fs::remove_dir_all(&dir);
    RemoveResult { removed: true, dir }
}

/// Ensure the managed extension matches the desired state for this routing
/// config. Idempotent.
pub fn ensure_routing_extension(
    routing: Option<&PiRouting>,
    agent_dir: Option<&Path>,
) -> ProvisionResult {
    let dir = extension_dir(agent_dir);

    if !has_routable_capability(routing) {
        let RemoveResult { removed, .. } = remove_routing_extension(agent_dir);
        return ProvisionResult {
            dir,
            action: if removed {
                ProvisionAction::Removed
            } else {
                ProvisionAction::Absent
            },
            models: ProvisionModels::default(),
            wrote: Vec::new(),
            pruned: Vec::new(),
        };
    }

    let existed_before = dir.exists();
    let (files, models) = desired_files(routing);

    let _ = fs::create_dir_all(&dir);

    let mut wrote: Vec<String> = Vec::new();
    for (rel, content) in &files {
        let full = dir.join(rel);
        let current = read_if_exists(&full);
        if current.as_deref() != Some(content.as_str()) {
            if let Some(parent) = full.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&full, content);
            wrote.push(rel.clone());
        }
    }

    // Marker: rewrite when its recorded hash differs from the current assets
    // hash (timestamp alone never forces a rewrite).
    let marker_path = dir.join(MARKER_FILE);
    let existing_marker = read_if_exists(&marker_path);
    if read_marker_hash(existing_marker.as_deref()).as_deref() != Some(PI_EXTENSION_ASSETS_HASH) {
        let _ = fs::write(&marker_path, marker_content(js::now_ms()));
        wrote.push(MARKER_FILE.to_string());
    }

    // Prune orphans: files not in the desired set + marker are stale.
    let mut allowed: Vec<String> = files.iter().map(|(rel, _)| rel.clone()).collect();
    allowed.push(MARKER_FILE.to_string());
    let mut pruned: Vec<String> = Vec::new();
    for rel in list_files_recursive(&dir) {
        if !allowed.iter().any(|a| a == &rel) {
            let _ = fs::remove_file(dir.join(&rel));
            pruned.push(rel);
        }
    }
    if !pruned.is_empty() {
        prune_empty_dirs(&dir);
    }

    let changed = !wrote.is_empty() || !pruned.is_empty();
    let action = if !existed_before {
        ProvisionAction::Created
    } else if changed {
        ProvisionAction::Updated
    } else {
        ProvisionAction::Unchanged
    };

    ProvisionResult {
        dir,
        action,
        models,
        wrote,
        pruned,
    }
}

/// Non-writing health check for `phantombot doctor`.
pub fn routing_extension_status(
    routing: Option<&PiRouting>,
    agent_dir: Option<&Path>,
) -> ExtensionStatus {
    let dir = extension_dir(agent_dir);
    let should_exist = has_routable_capability(routing);

    if !should_exist {
        let exists = dir.exists();
        return ExtensionStatus {
            should_exist,
            present: exists,
            drifted: exists,
            dir,
        };
    }

    let marker_raw = read_if_exists(&dir.join(MARKER_FILE));
    let present = dir.exists() && marker_raw.is_some();
    if !present {
        return ExtensionStatus {
            should_exist,
            present: false,
            drifted: true,
            dir,
        };
    }

    if read_marker_hash(marker_raw.as_deref()).as_deref() != Some(PI_EXTENSION_ASSETS_HASH) {
        return ExtensionStatus {
            should_exist,
            present: true,
            drifted: true,
            dir,
        };
    }

    let (files, _) = desired_files(routing);
    for (rel, content) in &files {
        let current = read_if_exists(&dir.join(rel));
        if current.as_deref() != Some(content.as_str()) {
            return ExtensionStatus {
                should_exist,
                present: true,
                drifted: true,
                dir,
            };
        }
    }

    let mut allowed: Vec<String> = files.iter().map(|(rel, _)| rel.clone()).collect();
    allowed.push(MARKER_FILE.to_string());
    for rel in list_files_recursive(&dir) {
        if !allowed.iter().any(|a| a == &rel) {
            return ExtensionStatus {
                should_exist,
                present: true,
                drifted: true,
                dir,
            };
        }
    }

    ExtensionStatus {
        should_exist,
        present: true,
        drifted: false,
        dir,
    }
}

/// The routing the managed extension should be stamped for: the first native
/// slot's routing that registers a tool (an image model), falling back to the
/// first CONFIGURED routing. Native INSTANCES count too.
pub fn effective_native_routing(harnesses: &Harnesses, persona: Option<&str>) -> Option<PiRouting> {
    let persona_chain = persona.and_then(|p| harnesses.personas.as_ref()?.get(p));
    let chain: &[String] = match persona_chain {
        Some(c) if !c.is_empty() => c,
        _ => &harnesses.chain,
    };
    let mut candidates: Vec<&PiRouting> = Vec::new();
    if let Some(top) = &harnesses.pi.routing {
        candidates.push(top);
    }
    if let Some(instances) = &harnesses.instances {
        for id in chain {
            if let Some(r) = instances.get(id).and_then(|i| i.routing.as_ref()) {
                candidates.push(r);
            }
        }
    }
    if let Some(capable) = candidates
        .iter()
        .find(|r| has_routable_capability(Some(*r)))
    {
        return Some((*capable).clone());
    }
    candidates
        .iter()
        .find(|r| routing_is_configured(Some(*r)))
        .map(|r| (*r).clone())
}

/// HOST-level desired routing for the managed extension dir: ONE dir per
/// machine, so the desired state must not depend on which persona asked.
pub fn host_desired_routing(layers: &[Harnesses]) -> Option<PiRouting> {
    let candidates: Vec<PiRouting> = layers
        .iter()
        .filter_map(|layer| effective_native_routing(layer, None))
        .collect();
    if let Some(capable) = candidates
        .iter()
        .find(|r| has_routable_capability(Some(*r)))
    {
        return Some(capable.clone());
    }
    candidates
        .iter()
        .find(|r| routing_is_configured(Some(*r)))
        .cloned()
}

/// The startup roster's config layers, in the order [`host_desired_routing`]
/// expects: default persona first, then autostart order. `load_persona_config`
/// returns the persona's own `harnesses` layer; a persona whose layer cannot be
/// read drops out (the reconcile must never block startup on one persona).
pub fn roster_layers(
    config: &Config,
    mut load_persona_config: impl FnMut(&str) -> Option<Harnesses>,
) -> Vec<Harnesses> {
    let autostart = config.autostart_personas.clone().unwrap_or_default();
    let mut layers: Vec<Harnesses> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for name in served_personas(&config.default_persona, &autostart) {
        if seen.iter().any(|s| s == &name) {
            continue;
        }
        seen.push(name.clone());
        let holds_this_layer = config
            .persona_layer
            .clone()
            .unwrap_or_else(|| config.default_persona.clone())
            == name;
        if holds_this_layer {
            layers.push(config.harnesses.clone());
            continue;
        }
        if let Some(layer) = load_persona_config(&name) {
            layers.push(layer);
        }
    }
    layers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ClaudeHarness, HarnessInstance, PiHarness};
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    fn agent_dir(tmp: &TempDir) -> PathBuf {
        tmp.path().join(".pi").join("agent")
    }

    fn ext_dir(tmp: &TempDir) -> PathBuf {
        agent_dir(tmp).join("extensions").join("capability-routing")
    }

    fn routing(primary: Option<&str>, image: Option<&str>, coding: Option<&str>) -> PiRouting {
        PiRouting {
            primary_model: primary.map(str::to_string),
            image_model: image.map(str::to_string),
            coding_model: coding.map(str::to_string),
            ..Default::default()
        }
    }

    fn image_only() -> PiRouting {
        routing(None, Some("gpt-4o"), None)
    }

    fn base_config(harnesses: Harnesses) -> Config {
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
            harnesses,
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

    fn harnesses_with(instances: Vec<(&str, PiRouting)>, chain: Vec<&str>) -> Harnesses {
        let mut map = std::collections::BTreeMap::new();
        for (id, r) in instances {
            map.insert(
                id.to_string(),
                HarnessInstance {
                    kind: "pi".to_string(),
                    bin: String::new(),
                    routing: Some(r),
                    max_old_space_mb: None,
                },
            );
        }
        Harnesses {
            chain: chain.into_iter().map(str::to_string).collect(),
            personas: None,
            own_bins: None,
            instances: Some(map),
            claude: ClaudeHarness {
                bin: String::new(),
                model: String::new(),
                fallback_model: String::new(),
            },
            pi: PiHarness::default(),
            codex: None,
        }
    }

    #[test]
    fn fresh_home_creates_all_source_files_routing_json_and_marker() {
        let tmp = TempDir::new().unwrap();
        let r = routing(
            Some("deepseek-v4-pro"),
            Some("gpt-4o"),
            Some("gpt-5.2-codex"),
        );
        let res = ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        assert_eq!(res.action, ProvisionAction::Created);
        assert_eq!(res.dir, ext_dir(&tmp));
        assert_eq!(
            res.models,
            ProvisionModels {
                primary_model: Some("deepseek-v4-pro".to_string()),
                image_model: Some("gpt-4o".to_string()),
            }
        );
        for (rel, _) in PI_EXTENSION_FILES {
            let full = ext_dir(&tmp).join(rel);
            assert!(full.exists(), "missing {rel}");
            let content = fs::read_to_string(&full).unwrap();
            assert!(content.contains("MANAGED BY PHANTOMBOT"));
        }
        let routing_json = fs::read_to_string(ext_dir(&tmp).join("routing.json")).unwrap();
        assert_eq!(
            routing_json,
            "{\n  \"primaryModel\": \"deepseek-v4-pro\",\n  \"imageModel\": \"gpt-4o\"\n}"
        );
        assert!(ext_dir(&tmp).join(MARKER_FILE).exists());
    }

    #[test]
    fn coding_model_alone_does_not_create_the_dir() {
        let tmp = TempDir::new().unwrap();
        let r = routing(Some("gpt-5.2"), None, Some("qwen-coder"));
        let res = ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        assert_eq!(res.action, ProvisionAction::Absent);
        assert!(res.wrote.is_empty());
        assert!(!ext_dir(&tmp).exists());
    }

    #[test]
    fn image_capability_stamps_the_dir_and_coding_fields_are_not_baked() {
        let tmp = TempDir::new().unwrap();
        let r = routing(Some("gpt-5.2"), Some("gpt-4o"), Some("qwen-coder"));
        let res = ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        assert_eq!(res.action, ProvisionAction::Created);
        let routing_json = fs::read_to_string(ext_dir(&tmp).join("routing.json")).unwrap();
        assert_eq!(
            routing_json,
            "{\n  \"primaryModel\": \"gpt-5.2\",\n  \"imageModel\": \"gpt-4o\"\n}"
        );
        assert!(!routing_json.contains("codingModel"));
    }

    #[test]
    fn primary_only_does_not_create_the_dir() {
        let tmp = TempDir::new().unwrap();
        let res = ensure_routing_extension(
            Some(&routing(Some("gpt-5.2"), None, None)),
            Some(&agent_dir(&tmp)),
        );
        assert_eq!(res.action, ProvisionAction::Absent);
        assert!(res.wrote.is_empty());
        assert!(!ext_dir(&tmp).exists());
    }

    #[test]
    fn undefined_routing_does_not_create_the_dir() {
        let tmp = TempDir::new().unwrap();
        let res = ensure_routing_extension(None, Some(&agent_dir(&tmp)));
        assert_eq!(res.action, ProvisionAction::Absent);
        assert!(!ext_dir(&tmp).exists());
    }

    #[test]
    fn blank_model_strings_count_as_unset() {
        let tmp = TempDir::new().unwrap();
        let res = ensure_routing_extension(
            Some(&routing(Some("gpt-5.2"), Some(""), Some("   "))),
            Some(&agent_dir(&tmp)),
        );
        assert_eq!(res.action, ProvisionAction::Absent);
        assert!(!ext_dir(&tmp).exists());
    }

    #[test]
    fn dropping_the_image_model_removes_a_previously_stamped_dir() {
        let tmp = TempDir::new().unwrap();
        ensure_routing_extension(Some(&image_only()), Some(&agent_dir(&tmp)));
        assert!(ext_dir(&tmp).exists());
        let res = ensure_routing_extension(
            Some(&routing(Some("gpt-5.2"), None, Some("qwen-coder"))),
            Some(&agent_dir(&tmp)),
        );
        assert_eq!(res.action, ProvisionAction::Removed);
        assert!(!ext_dir(&tmp).exists());
    }

    #[test]
    fn second_run_on_identical_input_is_unchanged() {
        let tmp = TempDir::new().unwrap();
        let r = routing(Some("gpt-5.2"), Some("gpt-4o"), None);
        ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        let second = ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        assert_eq!(second.action, ProvisionAction::Unchanged);
        assert!(second.wrote.is_empty());
    }

    #[test]
    fn prunes_a_stale_orphan_file_and_its_empty_dir() {
        let tmp = TempDir::new().unwrap();
        let r = routing(Some("gpt-5.2"), Some("gpt-4o"), None);
        ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        let stale_dir = ext_dir(&tmp).join("agents");
        fs::create_dir_all(&stale_dir).unwrap();
        let stale = stale_dir.join("coder.md");
        fs::write(&stale, "<!-- stale coder agent -->\n").unwrap();

        let res = ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        assert_eq!(res.action, ProvisionAction::Updated);
        assert!(res.pruned.contains(&"agents/coder.md".to_string()));
        assert!(!stale.exists());
        assert!(!stale_dir.exists());
        assert!(ext_dir(&tmp).join("routing.json").exists());
    }

    #[test]
    fn a_clean_second_run_prunes_nothing_and_stays_unchanged() {
        let tmp = TempDir::new().unwrap();
        let r = routing(Some("gpt-5.2"), Some("gpt-4o"), None);
        ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        let second = ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        assert_eq!(second.action, ProvisionAction::Unchanged);
        assert!(second.pruned.is_empty());
    }

    #[test]
    fn mutating_a_stamped_file_then_rerunning_restores_it() {
        let tmp = TempDir::new().unwrap();
        let r = routing(Some("gpt-5.2"), Some("gpt-4o"), None);
        ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        let tools_path = ext_dir(&tmp).join("tools.ts");
        let managed = fs::read_to_string(&tools_path).unwrap();
        fs::write(&tools_path, "// tampered\n").unwrap();

        let res = ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        assert_eq!(res.action, ProvisionAction::Updated);
        assert!(res.wrote.contains(&"tools.ts".to_string()));
        assert_eq!(fs::read_to_string(&tools_path).unwrap(), managed);
    }

    #[test]
    fn status_should_exist_but_missing_is_drifted() {
        let tmp = TempDir::new().unwrap();
        let status = routing_extension_status(Some(&image_only()), Some(&agent_dir(&tmp)));
        assert!(status.should_exist);
        assert!(!status.present);
        assert!(status.drifted);
        assert_eq!(status.dir, ext_dir(&tmp));
    }

    #[test]
    fn status_no_capability_fresh_home_is_absent_not_drifted() {
        let tmp = TempDir::new().unwrap();
        let status = routing_extension_status(
            Some(&routing(Some("x"), None, None)),
            Some(&agent_dir(&tmp)),
        );
        assert!(!status.should_exist);
        assert!(!status.present);
        assert!(!status.drifted);
    }

    #[test]
    fn status_coding_model_alone_is_not_should_exist() {
        let tmp = TempDir::new().unwrap();
        let status = routing_extension_status(
            Some(&routing(None, None, Some("x"))),
            Some(&agent_dir(&tmp)),
        );
        assert!(!status.should_exist);
        assert!(!status.present);
        assert!(!status.drifted);
    }

    #[test]
    fn status_clean_provision_is_not_drifted() {
        let tmp = TempDir::new().unwrap();
        let r = routing(Some("gpt-5.2"), Some("gpt-4o"), None);
        ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        let status = routing_extension_status(Some(&r), Some(&agent_dir(&tmp)));
        assert!(status.should_exist);
        assert!(status.present);
        assert!(!status.drifted);
    }

    #[test]
    fn status_mutated_source_file_reports_drift() {
        let tmp = TempDir::new().unwrap();
        let r = routing(Some("gpt-5.2"), Some("gpt-4o"), None);
        ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        fs::write(ext_dir(&tmp).join("index.ts"), "// tampered\n").unwrap();
        let status = routing_extension_status(Some(&r), Some(&agent_dir(&tmp)));
        assert!(status.present);
        assert!(status.drifted);
    }

    #[test]
    fn status_stale_orphan_file_reports_drift() {
        let tmp = TempDir::new().unwrap();
        let r = routing(Some("gpt-5.2"), Some("gpt-4o"), None);
        ensure_routing_extension(Some(&r), Some(&agent_dir(&tmp)));
        fs::write(ext_dir(&tmp).join("stale-orphan.md"), "x\n").unwrap();
        let status = routing_extension_status(Some(&r), Some(&agent_dir(&tmp)));
        assert!(status.should_exist);
        assert!(status.present);
        assert!(status.drifted);
    }

    #[test]
    fn status_different_routing_reports_drift() {
        let tmp = TempDir::new().unwrap();
        ensure_routing_extension(Some(&image_only()), Some(&agent_dir(&tmp)));
        let other = routing(None, Some("different-image"), None);
        let status = routing_extension_status(Some(&other), Some(&agent_dir(&tmp)));
        assert!(status.should_exist);
        assert!(status.present);
        assert!(status.drifted);
    }

    #[test]
    fn status_stamped_then_image_dropped_is_drifted() {
        let tmp = TempDir::new().unwrap();
        ensure_routing_extension(Some(&image_only()), Some(&agent_dir(&tmp)));
        let status = routing_extension_status(
            Some(&routing(Some("x"), None, None)),
            Some(&agent_dir(&tmp)),
        );
        assert!(!status.should_exist);
        assert!(status.present);
        assert!(status.drifted);
    }

    #[test]
    fn has_routable_capability_true_only_for_an_image_model() {
        assert!(has_routable_capability(Some(&image_only())));
        assert!(!has_routable_capability(Some(&routing(
            None,
            None,
            Some("qwen-coder")
        ))));
        assert!(!has_routable_capability(Some(&routing(
            Some("gpt-5.2"),
            None,
            None
        ))));
        assert!(!has_routable_capability(None));
        assert!(!has_routable_capability(Some(&routing(
            None,
            Some("  "),
            None
        ))));
    }

    #[test]
    fn remove_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        ensure_routing_extension(Some(&image_only()), Some(&agent_dir(&tmp)));
        assert!(ext_dir(&tmp).exists());
        let first = remove_routing_extension(Some(&agent_dir(&tmp)));
        assert!(first.removed);
        assert!(!ext_dir(&tmp).exists());
        let second = remove_routing_extension(Some(&agent_dir(&tmp)));
        assert!(!second.removed);
    }

    #[test]
    fn effective_native_routing_prefers_a_capable_instance_and_falls_back_to_configured() {
        let capable = harnesses_with(
            vec![("pi-primary", routing(Some("p"), Some("img"), None))],
            vec!["pi-primary"],
        );
        let got = effective_native_routing(&capable, None).expect("routing");
        assert_eq!(got.image_model.as_deref(), Some("img"));

        let configured = harnesses_with(
            vec![("pi-primary", routing(Some("p"), None, None))],
            vec!["pi-primary"],
        );
        let got = effective_native_routing(&configured, None).expect("routing");
        assert_eq!(got.primary_model.as_deref(), Some("p"));
        assert_eq!(got.image_model, None);

        let empty = harnesses_with(vec![], vec![]);
        assert_eq!(effective_native_routing(&empty, None), None);
    }

    #[test]
    fn effective_native_routing_uses_the_persona_chain_when_it_has_one() {
        let mut h = harnesses_with(
            vec![
                ("pi-a", routing(None, Some("global-img"), None)),
                ("pi-b", routing(None, Some("persona-img"), None)),
            ],
            vec!["pi-a"],
        );
        let mut personas = std::collections::BTreeMap::new();
        personas.insert("kai".to_string(), vec!["pi-b".to_string()]);
        h.personas = Some(personas);
        let got = effective_native_routing(&h, Some("kai")).expect("routing");
        assert_eq!(got.image_model.as_deref(), Some("persona-img"));
        let global = effective_native_routing(&h, Some("omar")).expect("routing");
        assert_eq!(global.image_model.as_deref(), Some("global-img"));
    }

    #[test]
    fn host_desired_routing_prefers_the_first_capable_layer() {
        let primary_only = harnesses_with(
            vec![("pi-primary", routing(Some("p"), None, None))],
            vec!["pi-primary"],
        );
        let capable = harnesses_with(
            vec![("pi-primary", routing(Some("p"), Some("img"), None))],
            vec!["pi-primary"],
        );
        let layers = [primary_only.clone(), capable];
        let got = host_desired_routing(&layers).expect("routing");
        assert_eq!(got.image_model.as_deref(), Some("img"));
        // configured-only fallback when nobody has an image model
        let got = host_desired_routing(std::slice::from_ref(&primary_only)).expect("routing");
        assert_eq!(got.primary_model.as_deref(), Some("p"));
        assert_eq!(host_desired_routing(&[]), None);
    }

    #[test]
    fn roster_layers_lead_with_the_default_persona_and_drop_unreadable_ones() {
        let mut config = base_config(harnesses_with(
            vec![("pi-a", routing(Some("default-p"), None, None))],
            vec!["pi-a"],
        ));
        config.autostart_personas = Some(vec!["kai".to_string(), "lena".to_string()]);
        config.persona_layer = Some("omar".to_string());
        let kai_layer = harnesses_with(
            vec![("pi-b", routing(None, Some("kai-img"), None))],
            vec!["pi-b"],
        );
        let mut loaded: Vec<String> = Vec::new();
        let layers = roster_layers(&config, |name| {
            loaded.push(name.to_string());
            if name == "kai" {
                Some(kai_layer.clone())
            } else {
                None
            }
        });
        assert_eq!(loaded, vec!["kai".to_string(), "lena".to_string()]);
        assert_eq!(layers.len(), 2);
        assert_eq!(
            effective_native_routing(&layers[0], None)
                .unwrap()
                .primary_model
                .as_deref(),
            Some("default-p")
        );
        assert_eq!(
            effective_native_routing(&layers[1], None)
                .unwrap()
                .image_model
                .as_deref(),
            Some("kai-img")
        );
    }

    #[test]
    fn roster_layers_ignores_config_when_persona_layer_names_another_persona() {
        let mut config = base_config(harnesses_with(vec![], vec![]));
        config.persona_layer = Some("kai".to_string());
        let mut loaded: Vec<String> = Vec::new();
        let _ = roster_layers(&config, |name| {
            loaded.push(name.to_string());
            None
        });
        assert_eq!(loaded, vec!["omar".to_string()]);
    }

    #[test]
    fn embedded_assets_hash_matches_the_embedded_sources() {
        let mut entries: Vec<&(&str, &str)> = PI_EXTENSION_FILES.iter().collect();
        entries.sort_by_key(|a| a.0.to_lowercase());
        let mut h = Sha256::new();
        for (rel, content) in entries {
            h.update(rel.as_bytes());
            h.update([0u8]);
            h.update(content.as_bytes());
            h.update([0u8]);
        }
        let digest: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(digest, PI_EXTENSION_ASSETS_HASH);
    }

    #[test]
    fn embedded_assets_match_the_repo_sources() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("pi-extension")
            .join("capability-routing");
        if !root.is_dir() {
            return; // crate built outside the monorepo checkout
        }
        for (rel, content) in PI_EXTENSION_FILES {
            let on_disk = fs::read_to_string(root.join(rel)).expect("repo source");
            assert_eq!(&on_disk, content, "drift in pi-extension/{rel}");
        }
    }
}
