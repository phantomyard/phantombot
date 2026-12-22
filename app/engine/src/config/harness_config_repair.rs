//! `phantombot doctor`'s WRITER for the legacy-`pi` reconcile
//! (`src/lib/harnessConfigRepair.ts`).
//!
//! The decision lives in `config/harness_reconcile.rs` (pure, shared with
//! `loadConfig`'s read-time mapping). This file only walks the config files
//! that can carry a harness chain — the host's global config.toml and every
//! persona's own config.toml — runs that decision on each, and, when repair is
//! on, writes the result.
//!
//! Safety rules (spec §5):
//!   - A file with zero changes is not touched and not reported. A
//!     claude-only or codex-only config is the normal case and produces no
//!     output at all.
//!   - Before any write the ORIGINAL bytes are copied to
//!     `config.toml.bak-<timestamp>`, then the new document is written to a
//!     temp file and renamed over the original, so a crash mid-write can never
//!     leave a truncated config.
//!   - The reconcile output contains no legacy ids, so the second run finds
//!     nothing to change and the file stays byte-identical.
//!   - An unparseable file is reported and left alone; repair never guesses.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::harness_reconcile::{
    reconcile_harness_toml, NativeKeyProbe, ReconcileChange, ReconcileFacts,
};
use crate::js;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessConfigFile {
    pub path: String,
    /// Persona owning this file; `None` = the host's global config.toml.
    pub persona: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessConfigFileResult {
    pub path: String,
    pub persona: Option<String>,
    pub changes: Vec<ReconcileChange>,
    /// True when repair wrote the reconciled document.
    pub written: bool,
    pub backup_path: Option<String>,
    pub error: Option<String>,
}

/// The global config plus every persona's own config.toml that exists
/// (every subdirectory of `personas_dir`, sorted).
pub fn list_harness_config_files(global_path: &str, personas_dir: &str) -> Vec<HarnessConfigFile> {
    let mut out = vec![HarnessConfigFile {
        path: global_path.to_string(),
        persona: None,
    }];
    let mut names: Vec<String> = fs::read_dir(personas_dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    for name in names {
        out.push(HarnessConfigFile {
            path: Path::new(personas_dir)
                .join(&name)
                .join("config.toml")
                .to_string_lossy()
                .into_owned(),
            persona: Some(name),
        });
    }
    out
}

pub struct ReconcileHarnessConfigFilesInput<'a> {
    pub files: &'a [HarnessConfigFile],
    /// Effective routing presence for the chain owned by `persona` (`None` =
    /// the host's own chain). Must be the SAME resolved routing `loadConfig`
    /// sees, or doctor and startup could map one entry two ways.
    pub routing_configured: &'a dyn Fn(Option<&str>) -> bool,
    /// Live probe result — doctor always knows, unlike read time.
    pub host_pi_installed: bool,
    /// Key resolvability per native slot (`config/native_key_copy.rs`).
    /// Omitted (or returning `None`) never blocks the switch — read time has
    /// no vault open; doctor's copy pass gives the real answer.
    pub native_key_resolvable: Option<NativeKeyProbe<'a>>,
    pub repair: bool,
    /// Test hook for the backup stamp; `SystemTime::now()` in production.
    pub now_ms: Option<f64>,
}

pub fn reconcile_harness_config_files(
    input: &ReconcileHarnessConfigFilesInput<'_>,
) -> Vec<HarnessConfigFileResult> {
    let mut results = Vec::new();
    for file in input.files {
        let raw = match fs::read_to_string(&file.path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                results.push(HarnessConfigFileResult {
                    path: file.path.clone(),
                    persona: file.persona.clone(),
                    changes: Vec::new(),
                    written: false,
                    backup_path: None,
                    error: Some(format!("unreadable: {e}")),
                });
                continue;
            }
        };

        let toml: toml::Table = match raw.parse() {
            Ok(t) => t,
            Err(e) => {
                results.push(HarnessConfigFileResult {
                    path: file.path.clone(),
                    persona: file.persona.clone(),
                    changes: Vec::new(),
                    written: false,
                    backup_path: None,
                    error: Some(format!("unparseable config.toml, left untouched: {e}")),
                });
                continue;
            }
        };

        // A persona file's own `[harnesses].chain` belongs to that persona; a
        // `[harnesses.personas.<name>]` chain in the global file to <name>.
        let routing = |chain_persona: Option<&str>| {
            (input.routing_configured)(chain_persona.or(file.persona.as_deref()))
        };
        let key_probe: Option<NativeKeyProbe<'_>> = match input.native_key_resolvable {
            Some(probe) => Some(&|chain_persona: Option<&str>, instance_id: Option<&str>| {
                probe(chain_persona.or(file.persona.as_deref()), instance_id)
            }),
            None => None,
        };
        let facts = ReconcileFacts {
            routing_configured: &routing,
            host_pi_installed: Some(input.host_pi_installed),
            native_key_resolvable: key_probe,
        };
        let reconciled = reconcile_harness_toml(&toml, &facts);
        if reconciled.changes.is_empty() {
            continue;
        }

        let mut result = HarnessConfigFileResult {
            path: file.path.clone(),
            persona: file.persona.clone(),
            changes: reconciled.changes,
            written: false,
            backup_path: None,
            error: None,
        };
        if input.repair {
            match write_reconciled(&file.path, &reconciled.toml, input.now_ms) {
                Ok(backup_path) => {
                    result.written = true;
                    result.backup_path = Some(backup_path);
                }
                Err(e) => result.error = Some(format!("write failed, config unchanged: {e}")),
            }
        }
        results.push(result);
    }
    results
}

fn backup_stamp(now_ms: Option<f64>) -> String {
    let ms = now_ms.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as f64)
            .unwrap_or(0.0)
    });
    js::iso(ms).replace([':', '.'], "-")
}

fn write_reconciled(
    path: &str,
    next: &toml::Table,
    now_ms: Option<f64>,
) -> std::io::Result<String> {
    let stamp = backup_stamp(now_ms);
    let backup_path = format!("{path}.bak-{stamp}");
    fs::copy(path, &backup_path)?;
    let body = toml::to_string(next)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let tmp = format!("{path}.{}.tmp", std::process::id());
    fs::write(&tmp, format!("{body}\n"))?;
    fs::rename(&tmp, path)?;
    Ok(backup_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn tmpdir() -> std::path::PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "pb-harness-repair-{}-{}-{}",
            std::process::id(),
            n,
            js::iso(0.0).replace([':', '.'], "-")
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn fixed_now() -> f64 {
        1_766_000_000_000.0 // 2025-12-15T09:33:20.000Z
    }

    #[test]
    fn lists_global_plus_sorted_persona_dirs() {
        let dir = tmpdir();
        let personas = dir.join("personas");
        write(&personas.join("zeta/config.toml"), "");
        write(&personas.join("alpha/config.toml"), "");
        fs::create_dir_all(personas.join("empty")).unwrap();
        fs::write(personas.join("stray.txt"), "").unwrap();
        let global = dir.join("config.toml");
        let files = list_harness_config_files(global.to_str().unwrap(), personas.to_str().unwrap());
        assert_eq!(
            files,
            vec![
                HarnessConfigFile {
                    path: global.to_string_lossy().into_owned(),
                    persona: None
                },
                HarnessConfigFile {
                    path: personas
                        .join("alpha/config.toml")
                        .to_string_lossy()
                        .into_owned(),
                    persona: Some("alpha".into())
                },
                HarnessConfigFile {
                    path: personas
                        .join("empty/config.toml")
                        .to_string_lossy()
                        .into_owned(),
                    persona: Some("empty".into())
                },
                HarnessConfigFile {
                    path: personas
                        .join("zeta/config.toml")
                        .to_string_lossy()
                        .into_owned(),
                    persona: Some("zeta".into())
                },
            ]
        );
    }

    #[test]
    fn missing_personas_dir_lists_only_the_global_file() {
        let dir = tmpdir();
        let global = dir.join("config.toml");
        let files =
            list_harness_config_files(global.to_str().unwrap(), dir.join("nope").to_str().unwrap());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].persona, None);
    }

    #[test]
    fn zero_change_configs_are_not_touched_and_not_reported() {
        let dir = tmpdir();
        let path = dir.join("config.toml");
        let body = "[harnesses]\nchain = [\"claude\", \"codex\"]\n";
        write(&path, body);
        let files = vec![HarnessConfigFile {
            path: path.to_string_lossy().into_owned(),
            persona: None,
        }];
        let routing = |_: Option<&str>| false;
        let out = reconcile_harness_config_files(&ReconcileHarnessConfigFilesInput {
            files: &files,
            routing_configured: &routing,
            host_pi_installed: false,
            native_key_resolvable: None,
            repair: true,
            now_ms: Some(fixed_now()),
        });
        assert!(out.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
    }

    #[test]
    fn repair_writes_backup_and_second_pass_is_byte_identical() {
        let dir = tmpdir();
        let path = dir.join("config.toml");
        let body = "[harnesses]\nchain = [\"pi\"]\n";
        write(&path, body);
        let files = vec![HarnessConfigFile {
            path: path.to_string_lossy().into_owned(),
            persona: None,
        }];
        let routing = |_: Option<&str>| false;
        let input = ReconcileHarnessConfigFilesInput {
            files: &files,
            routing_configured: &routing,
            host_pi_installed: false,
            native_key_resolvable: None,
            repair: true,
            now_ms: Some(fixed_now()),
        };
        let out = reconcile_harness_config_files(&input);
        assert_eq!(out.len(), 1);
        assert!(out[0].written);
        assert_eq!(out[0].changes.len(), 1);
        assert_eq!(out[0].changes[0].to, r#"["native"]"#);
        assert!(out[0].error.is_none());
        let backup = out[0].backup_path.clone().unwrap();
        assert!(backup.ends_with(&format!(
            "config.toml.bak-{}",
            backup_stamp(Some(fixed_now()))
        )));
        assert_eq!(fs::read_to_string(&backup).unwrap(), body);

        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("native"));
        assert!(!written.contains("\"pi\""));

        // Second pass: no changes, no report, file byte-identical.
        let again = reconcile_harness_config_files(&input);
        assert!(again.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), written);
    }

    #[test]
    fn repair_off_reports_without_writing() {
        let dir = tmpdir();
        let path = dir.join("config.toml");
        let body = "[harnesses]\nchain = [\"pi\"]\n";
        write(&path, body);
        let files = vec![HarnessConfigFile {
            path: path.to_string_lossy().into_owned(),
            persona: None,
        }];
        let routing = |_: Option<&str>| false;
        let out = reconcile_harness_config_files(&ReconcileHarnessConfigFilesInput {
            files: &files,
            routing_configured: &routing,
            host_pi_installed: false,
            native_key_resolvable: None,
            repair: false,
            now_ms: None,
        });
        assert_eq!(out.len(), 1);
        assert!(!out[0].written);
        assert!(out[0].backup_path.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
    }

    #[test]
    fn unparseable_file_is_reported_and_left_alone() {
        let dir = tmpdir();
        let path = dir.join("config.toml");
        let body = "[harnesses\nchain = nope";
        write(&path, body);
        let files = vec![HarnessConfigFile {
            path: path.to_string_lossy().into_owned(),
            persona: None,
        }];
        let routing = |_: Option<&str>| true;
        let out = reconcile_harness_config_files(&ReconcileHarnessConfigFilesInput {
            files: &files,
            routing_configured: &routing,
            host_pi_installed: true,
            native_key_resolvable: None,
            repair: true,
            now_ms: Some(fixed_now()),
        });
        assert_eq!(out.len(), 1);
        assert!(!out[0].written);
        assert!(out[0]
            .error
            .as_deref()
            .unwrap()
            .starts_with("unparseable config.toml, left untouched:"));
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn missing_file_is_skipped_but_unreadable_is_reported() {
        let dir = tmpdir();
        let missing = dir.join("config.toml");
        let not_dir = dir.join("file");
        write(&not_dir, "");
        let unreadable = not_dir.join("config.toml");
        let files = vec![
            HarnessConfigFile {
                path: missing.to_string_lossy().into_owned(),
                persona: None,
            },
            HarnessConfigFile {
                path: unreadable.to_string_lossy().into_owned(),
                persona: Some("x".into()),
            },
        ];
        let routing = |_: Option<&str>| true;
        let out = reconcile_harness_config_files(&ReconcileHarnessConfigFilesInput {
            files: &files,
            routing_configured: &routing,
            host_pi_installed: true,
            native_key_resolvable: None,
            repair: true,
            now_ms: Some(fixed_now()),
        });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].persona.as_deref(), Some("x"));
        assert!(out[0].error.as_deref().unwrap().starts_with("unreadable:"));
    }

    #[test]
    fn routing_and_key_probe_get_the_owning_persona() {
        let dir = tmpdir();
        let global = dir.join("config.toml");
        write(
            &global,
            "[harnesses]\nchain = [\"pi\"]\n\n[harnesses.personas.omar]\nchain = [\"pi\"]\n",
        );
        let own = dir.join("personas/omar/config.toml");
        write(&own, "[harnesses]\nchain = [\"pi\"]\n");
        let files = [
            HarnessConfigFile {
                path: global.to_string_lossy().into_owned(),
                persona: None,
            },
            HarnessConfigFile {
                path: own.to_string_lossy().into_owned(),
                persona: Some("omar".into()),
            },
        ];

        // Only `omar` has routing configured; everyone else has none. Host pi
        // installed, key unresolvable -> an unconfigured slot stays pi-host,
        // the routed one goes native.
        let routing = |p: Option<&str>| p == Some("omar");
        let seen: std::cell::RefCell<Vec<Option<String>>> = std::cell::RefCell::new(Vec::new());
        let key = |p: Option<&str>, _id: Option<&str>| {
            seen.borrow_mut().push(p.map(str::to_string));
            Some(false)
        };
        let probe: NativeKeyProbe<'_> = &key;
        let out = reconcile_harness_config_files(&ReconcileHarnessConfigFilesInput {
            files: &files[..1],
            routing_configured: &routing,
            host_pi_installed: true,
            native_key_resolvable: Some(probe),
            repair: false,
            now_ms: None,
        });
        // Global file: host chain has no routing -> pi-host; personas.omar
        // chain has routing + key unresolvable + host pi -> pi-host (stays).
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].path, global.to_string_lossy());
        assert_eq!(out[0].changes.len(), 2);
        assert_eq!(out[0].changes[0].path, "harnesses.chain");
        assert_eq!(out[0].changes[0].to, r#"["pi-host"]"#);
        assert_eq!(out[0].changes[1].path, "harnesses.personas.omar.chain");
        assert_eq!(out[0].changes[1].to, r#"["pi-host"]"#);
        // Both the host's own chain (None) and personas.omar's chain (Some)
        // were probed with their owning persona.
        assert_eq!(&*seen.borrow(), &[None, Some("omar".to_string())]);

        // Persona file: its own chain resolves to persona `omar` -> routing
        // configured + key unresolvable + host pi installed -> pi-host.
        let own_out = reconcile_harness_config_files(&ReconcileHarnessConfigFilesInput {
            files: &files[1..],
            routing_configured: &routing,
            host_pi_installed: true,
            native_key_resolvable: Some(probe),
            repair: false,
            now_ms: None,
        });
        assert_eq!(own_out.len(), 1);
        assert_eq!(own_out[0].changes.len(), 1);
        assert_eq!(own_out[0].changes[0].to, r#"["pi-host"]"#);
    }

    #[test]
    fn persona_file_own_chain_uses_persona_routing_fact() {
        let dir = tmpdir();
        let own = dir.join("personas/ada/config.toml");
        write(&own, "[harnesses]\nchain = [\"pi\"]\n");
        let files = vec![HarnessConfigFile {
            path: own.to_string_lossy().into_owned(),
            persona: Some("ada".into()),
        }];
        let routing = |p: Option<&str>| p == Some("ada");
        let out = reconcile_harness_config_files(&ReconcileHarnessConfigFilesInput {
            files: &files,
            routing_configured: &routing,
            host_pi_installed: false,
            native_key_resolvable: None,
            repair: false,
            now_ms: None,
        });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].changes[0].to, r#"["native"]"#);
    }

    #[test]
    fn backup_stamp_matches_js_to_iso_string() {
        assert_eq!(backup_stamp(Some(0.0)), "1970-01-01T00-00-00-000Z");
        assert_eq!(
            backup_stamp(Some(1_766_000_000_123.0)),
            "2025-12-17T19-33-20-123Z"
        );
    }
}
