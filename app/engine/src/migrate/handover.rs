//! S-last c — the PhantomChat Electron hand-over proof and the gated removal
//! of its profile (app/PLAN.md).
//!
//! The Electron app keeps its decision-model, embeddings and voice-model API
//! keys under Electron `safeStorage` (OS keychain / DPAPI / libsecret), which
//! only Electron can decrypt. So the LAST Electron update itself decrypts
//! every key and hands it to the persona vault through `phantomyard-ai`, then
//! writes a hand-over receipt into its `userData` directory:
//!
//!   <userData>/phantomyard-handover.json
//!
//!   {
//!     "version": 1,
//!     "complete": true,
//!     "keys": [
//!       {
//!         "persona": "robbie",
//!         "name": "PHANTOMBOT_JEV_API_KEY",
//!         "sha256": "<sha256 of the plaintext key, lower-case hex>",
//!         "encrypted_sha256": "<sha256 of the encrypted original in the profile>"
//!       }
//!     ],
//!     "keyless": [
//!       {
//!         "source": "voice-models.enc",
//!         "encrypted_sha256": "<sha256 of the encrypted original in the profile>"
//!       }
//!     ]
//!   }
//!
//! `encrypted_sha256` is the SHA-256 of the ASCII of the base64 `key` string
//! for `decision-model.json` and `embeddings.json`, and of the raw file bytes
//! for `voice-models.enc` (the whole file is one safeStorage ciphertext).
//! `keyless` (optional) lists encrypted originals that carry no key to hand
//! over — e.g. a `voice-models.enc` with no apiKey in either direction, which
//! the Electron app keeps for its provider/model picks — proven by the exact
//! digest of the bytes that were inspected. Such a blob needs no key row; a
//! digest that no longer matches leaves the original uncovered.
//!
//! This module is the other half of the proof. It VERIFIES the receipt —
//! every handed-over key decrypts out of its persona vault to the recorded
//! SHA-256, and every encrypted key original still in the profile is covered
//! by a receipt entry — and only then backs the profile up (hashed manifest,
//! verified) and removes it. Without a receipt, with `complete: false`, or
//! with any key that does not verify, the profile is left alone and the
//! outcome names the keys the user has to re-enter. Electron stays installed
//! in that case too.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::backup::migrate_backups_root;
use super::detect::{Roots, APP_DIR};
use crate::vault::identity;
use crate::vault::store::Vault;

/// The receipt the Electron update writes into its `userData` dir.
pub const HANDOVER_FILE: &str = "phantomyard-handover.json";
/// Electron's decision-model key file (`{enabled, provider, model, key}`).
pub const DECISION_MODEL_FILE: &str = "decision-model.json";
/// Electron's embeddings key file (`{provider, baseUrl?, model?, key?}`).
pub const EMBEDDINGS_FILE: &str = "embeddings.json";
/// Electron's voice-model file — one safeStorage ciphertext for the whole file.
pub const VOICE_MODELS_FILE: &str = "voice-models.enc";
/// Where Chromium keeps the page's databases (sign-in, chats) in the profile.
const PAGE_STORAGE_DIR: &str = "IndexedDB";
/// The only receipt version this build understands.
pub const HANDOVER_VERSION: u32 = 1;

/// One handed-over key: where it landed (vault persona + name) and both
/// digests that prove the hand-over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandedKey {
    pub persona: String,
    pub name: String,
    /// SHA-256 of the plaintext key (lower-case hex).
    pub sha256: String,
    /// SHA-256 of the encrypted original in the profile (lower-case hex).
    pub encrypted_sha256: String,
}

/// One encrypted original in the profile that carries no key to hand over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeylessOriginal {
    /// File name the original came from (e.g. `voice-models.enc`).
    pub source: String,
    /// SHA-256 of the encrypted original bytes (lower-case hex).
    pub encrypted_sha256: String,
}

/// The parsed `<userData>/phantomyard-handover.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub version: u32,
    pub complete: bool,
    pub error: Option<String>,
    pub keys: Vec<HandedKey>,
    /// Encrypted originals the Electron app inspected and found to hold no key.
    pub keyless: Vec<KeylessOriginal>,
}

/// One encrypted key original still sitting in the profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptedBlob {
    /// File name the blob came from.
    pub source: &'static str,
    pub sha256: String,
}

/// The verdict of [`verify_handover`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proof {
    /// No PhantomChat profile on this host.
    NothingToDo,
    /// Every handed-over key decrypts to its recorded digest and every
    /// encrypted original is covered.
    Proven { keys: Vec<HandedKey> },
    /// The hand-over is not proven: the profile must stay. `keys_to_reenter`
    /// names the keys the user has to enter again (may be empty when the
    /// problem is not a specific key, e.g. no receipt at all).
    NotProven {
        reasons: Vec<String>,
        keys_to_reenter: Vec<String>,
    },
}

/// A verified move of the Electron desktop persona store
/// (`<userData>/phantombot`) into the new desktop app's engine root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relocated {
    pub from: PathBuf,
    pub to: PathBuf,
    pub files: usize,
    pub bytes: u64,
}

/// What the full hand-over step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoverOutcome {
    /// No PhantomChat profile on this host.
    NoProfile,
    /// The proof was not there; the profile is untouched.
    Kept {
        reasons: Vec<String>,
        keys_to_reenter: Vec<String>,
    },
    /// The proof holds, but the Electron desktop persona store
    /// (`<userData>/phantombot`) could not be relocated because the new
    /// desktop engine root already exists there. Nothing was backed up, moved
    /// or removed — refusing is safer than merging over a live root.
    StoreConflict { from: PathBuf, to: PathBuf },
    /// The profile was backed up (verified), the desktop persona store was
    /// relocated (when present) and the profile removed. The Electron program
    /// itself is removed with it when its install dir is known: `app_removed`
    /// lists what was deleted, `app_left` what could not be (path + reason) —
    /// a failed program removal never undoes the proven hand-over.
    Removed {
        backup_dir: PathBuf,
        files: usize,
        bytes: u64,
        keys: Vec<HandedKey>,
        relocated: Option<Relocated>,
        app_removed: Vec<PathBuf>,
        app_left: Vec<(PathBuf, String)>,
    },
}

/// A failed hand-over step (I/O or a damaged backup — never "not proven",
/// which is a [`HandoverOutcome::Kept`]).
#[derive(Debug)]
pub enum HandoverError {
    Io(PathBuf, io::Error),
    /// The backup copy does not match the profile it was taken from.
    BackupMismatch {
        path: PathBuf,
        detail: String,
    },
    /// The profile could not be removed after its backup was verified.
    RemoveFailed {
        path: PathBuf,
        detail: String,
    },
    /// The verified copy of the desktop persona store is in place, but the
    /// original could not be fully removed: both paths are named and the
    /// copy is kept, never deleted on a failed walk.
    SourceRemoveFailed {
        source: PathBuf,
        copy: PathBuf,
        detail: String,
    },
}

impl std::fmt::Display for HandoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HandoverError::Io(p, e) => write!(f, "{}: {e}", p.display()),
            HandoverError::BackupMismatch { path, detail } => {
                write!(
                    f,
                    "copy failed verification at {}: {detail}",
                    path.display()
                )
            }
            HandoverError::RemoveFailed { path, detail } => {
                write!(
                    f,
                    "could not remove the PhantomChat profile {}: {detail}",
                    path.display()
                )
            }
            HandoverError::SourceRemoveFailed {
                source,
                copy,
                detail,
            } => write!(
                f,
                "the desktop persona store was copied to {} but its original {} could not be removed: {detail}; the verified copy is kept",
                copy.display(),
                source.display()
            ),
        }
    }
}

impl std::error::Error for HandoverError {}

fn io_err(path: &Path, err: io::Error) -> HandoverError {
    HandoverError::Io(path.to_path_buf(), err)
}

/// SHA-256 of bytes, lower-case hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn read_sha256_file(path: &Path) -> Result<String, io::Error> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// [`read_sha256_file`] for the desktop switch (`desktop/switch.rs`).
pub(crate) fn collect_file_hash(path: &Path) -> io::Result<String> {
    read_sha256_file(path)
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The encrypted key originals still present in the profile.
///
/// `decision-model.json` and `embeddings.json` hold one base64 `key` string;
/// `voice-models.enc` is a whole-file safeStorage ciphertext. A file that is
/// present but unreadable or malformed is an error — the proof cannot be
/// checked against a profile that does not parse.
pub fn encrypted_blobs(profile_dir: &Path) -> Result<Vec<EncryptedBlob>, String> {
    let mut out = Vec::new();
    for (source, file) in [
        (DECISION_MODEL_FILE, DECISION_MODEL_FILE),
        (EMBEDDINGS_FILE, EMBEDDINGS_FILE),
    ] {
        let path = profile_dir.join(file);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{source} could not be read: {e}")),
        };
        if raw.trim().is_empty() {
            continue;
        }
        let parsed: Value =
            serde_json::from_str(&raw).map_err(|e| format!("{source} is not valid JSON: {e}"))?;
        if let Some(key) = parsed.get("key").and_then(Value::as_str) {
            if !key.is_empty() {
                out.push(EncryptedBlob {
                    source,
                    sha256: sha256_hex(key.as_bytes()),
                });
            }
        }
    }
    let voice = profile_dir.join(VOICE_MODELS_FILE);
    match fs::metadata(&voice) {
        Ok(meta) if meta.is_file() => {
            let sha256 = read_sha256_file(&voice)
                .map_err(|e| format!("{VOICE_MODELS_FILE} could not be read: {e}"))?;
            out.push(EncryptedBlob {
                source: VOICE_MODELS_FILE,
                sha256,
            });
        }
        Ok(_) => return Err(format!("{VOICE_MODELS_FILE} is not a regular file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{VOICE_MODELS_FILE} could not be read: {e}")),
    }
    Ok(out)
}

/// Parse the hand-over receipt. `Ok(None)` when the Electron update has not
/// written one (the profile is then not proven).
pub fn read_receipt(profile_dir: &Path) -> Result<Option<Receipt>, String> {
    let path = profile_dir.join(HANDOVER_FILE);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{HANDOVER_FILE} could not be read: {e}")),
    };
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("{HANDOVER_FILE} is not valid JSON: {e}"))?;
    let version = parsed
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{HANDOVER_FILE} has no version"))?;
    if version > u64::from(u32::MAX) {
        return Err(format!("{HANDOVER_FILE} has an unknown version {version}"));
    }
    let complete = parsed
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error = parsed
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut keys = Vec::new();
    if let Some(list) = parsed.get("keys").and_then(Value::as_array) {
        for (i, item) in list.iter().enumerate() {
            let persona = item.get("persona").and_then(Value::as_str);
            let name = item.get("name").and_then(Value::as_str);
            let sha256 = item.get("sha256").and_then(Value::as_str);
            let encrypted_sha256 = item.get("encrypted_sha256").and_then(Value::as_str);
            let (Some(persona), Some(name), Some(sha256), Some(encrypted_sha256)) =
                (persona, name, sha256, encrypted_sha256)
            else {
                return Err(format!(
                    "{HANDOVER_FILE} key entry {i} is missing persona/name/sha256/encrypted_sha256"
                ));
            };
            if persona.is_empty()
                || name.is_empty()
                || !is_hex64(sha256)
                || !is_hex64(encrypted_sha256)
            {
                return Err(format!("{HANDOVER_FILE} key entry {i} is malformed"));
            }
            keys.push(HandedKey {
                persona: persona.to_string(),
                name: name.to_string(),
                sha256: sha256.to_string(),
                encrypted_sha256: encrypted_sha256.to_string(),
            });
        }
    }
    let mut keyless = Vec::new();
    if let Some(list) = parsed.get("keyless").and_then(Value::as_array) {
        for (i, item) in list.iter().enumerate() {
            let source = item.get("source").and_then(Value::as_str);
            let encrypted_sha256 = item.get("encrypted_sha256").and_then(Value::as_str);
            let (Some(source), Some(encrypted_sha256)) = (source, encrypted_sha256) else {
                return Err(format!(
                    "{HANDOVER_FILE} keyless entry {i} is missing source/encrypted_sha256"
                ));
            };
            if source.is_empty() || !is_hex64(encrypted_sha256) {
                return Err(format!("{HANDOVER_FILE} keyless entry {i} is malformed"));
            }
            keyless.push(KeylessOriginal {
                source: source.to_string(),
                encrypted_sha256: encrypted_sha256.to_string(),
            });
        }
    }
    Ok(Some(Receipt {
        version: version as u32,
        complete,
        error,
        keys,
        keyless,
    }))
}

/// The desktop persona store's data dir inside the profile:
/// `<userData>/phantombot/data/phantombot`. The Electron host runs its engine
/// on `--root <userData>/phantombot` (`electron/phantombot/client.ts`), whose
/// scope puts the engine's data dir at `<root>/data/phantombot` — the
/// `personas/` there holds the desktop persona vaults the hand-over writes
/// into (the bridge's `persona.secrets.set` writes into the vault of the host
/// engine it runs, never the standalone phantombot store), and the relocation
/// moves the whole root with them.
pub fn desktop_store_data_dir(profile_dir: &Path) -> PathBuf {
    desktop_store_dir(profile_dir).join("data").join(APP_DIR)
}

/// The relocated desktop persona store's data dir:
/// `<app_data>/phantombot/data/phantombot` — the twin of
/// [`desktop_store_data_dir`] once [`relocate_desktop_store`] has moved the
/// store into the new desktop app's engine root.
pub fn relocated_store_data_dir(root: &Roots) -> PathBuf {
    root.desktop_engine_root().join("data").join(APP_DIR)
}

/// Check the receipt against the desktop persona vaults and the profile.
/// Read-only: nothing is written, removed or decrypted beyond opening the
/// vaults. The vaults are accepted from the profile's desktop store or from
/// the relocated store in the new desktop app's engine root, so a run that
/// stopped part-way through moving the store still proves the hand-over
/// instead of misreporting the handed keys as lost.
pub fn verify_handover(roots: &Roots) -> Proof {
    let profile_dir = roots.phantomchat_user_data_dir();
    verify_handover_across(
        &profile_dir,
        &[
            desktop_store_data_dir(&profile_dir),
            relocated_store_data_dir(roots),
        ],
    )
}

/// As [`verify_handover`], with one persona-store data dir injected for
/// tests. The dir is `.../phantombot`, whose `personas/` holds the vaults.
pub fn verify_handover_in(profile_dir: &Path, app_data_dir: &Path) -> Proof {
    verify_handover_across(profile_dir, &[app_data_dir.to_path_buf()])
}

/// The proof against any of the given persona-store data dirs: a handed-over
/// key counts as present when one store's vault decrypts it to its recorded
/// digest.
fn verify_handover_across(profile_dir: &Path, app_data_dirs: &[PathBuf]) -> Proof {
    if !profile_dir.is_dir() {
        return Proof::NothingToDo;
    }
    let blobs = match encrypted_blobs(profile_dir) {
        Ok(blobs) => blobs,
        Err(reason) => {
            return Proof::NotProven {
                reasons: vec![reason],
                keys_to_reenter: Vec::new(),
            }
        }
    };
    let receipt = match read_receipt(profile_dir) {
        Ok(Some(receipt)) => receipt,
        Ok(None) => {
            return Proof::NotProven {
                reasons: vec![format!(
                    "no hand-over receipt ({HANDOVER_FILE}) in the PhantomChat profile"
                )],
                keys_to_reenter: Vec::new(),
            }
        }
        Err(reason) => {
            return Proof::NotProven {
                reasons: vec![reason],
                keys_to_reenter: Vec::new(),
            }
        }
    };

    let mut reasons = Vec::new();
    let mut reenter = Vec::new();
    if receipt.version != HANDOVER_VERSION {
        return Proof::NotProven {
            reasons: vec![format!(
                "{HANDOVER_FILE} is version {}, this build reads version {HANDOVER_VERSION}",
                receipt.version
            )],
            keys_to_reenter: Vec::new(),
        };
    }
    if !receipt.complete {
        reasons.push(format!(
            "{HANDOVER_FILE} is not complete: the Electron update did not finish the hand-over"
        ));
    }
    if let Some(error) = &receipt.error {
        reasons.push(format!("the Electron hand-over reported: {error}"));
    }

    for key in &receipt.keys {
        if key.persona.contains('/')
            || key.persona.contains('\\')
            || key.persona == ".."
            || key.persona == "."
        {
            reasons.push(format!(
                "receipt names an invalid persona {:?}",
                key.persona
            ));
            reenter.push(key.name.clone());
            continue;
        }
        let mut matched = false;
        let mut mismatched = false;
        for data_dir in app_data_dirs {
            let persona_dir = data_dir.join("personas").join(&key.persona);
            let value = identity::read_secret(&persona_dir).and_then(|secret| {
                let vault = Vault::open_existing(&persona_dir, &secret).ok()?;
                match vault.get(&key.name).ok()? {
                    Some(Ok(value)) => Some(value),
                    _ => None,
                }
            });
            match value {
                Some(value) if sha256_hex(value.as_bytes()) == key.sha256 => {
                    matched = true;
                    break;
                }
                Some(_) => mismatched = true,
                None => {}
            }
        }
        if matched {
            continue;
        }
        if mismatched {
            reasons.push(format!(
                "{} in persona {} does not match the handed-over key",
                key.name, key.persona
            ));
        } else {
            reasons.push(format!(
                "{} is not in persona {}'s vault (or will not decrypt)",
                key.name, key.persona
            ));
        }
        reenter.push(key.name.clone());
    }

    // Every encrypted original still in the profile must have been handed
    // over: an uncovered blob means Electron still holds a key nobody moved.
    // A blob recorded under `keyless` with the SAME source and exact digest
    // was inspected by Electron and holds no key to hand over (e.g. a
    // voice-models.enc with no apiKey), so it needs no key row — a changed
    // file no longer matches its digest and stays uncovered.
    for blob in &blobs {
        let covered = receipt
            .keys
            .iter()
            .any(|k| k.encrypted_sha256 == blob.sha256)
            || receipt
                .keyless
                .iter()
                .any(|k| k.source == blob.source && k.encrypted_sha256 == blob.sha256);
        if !covered {
            reasons.push(format!(
                "{} holds an encrypted key the hand-over did not cover",
                blob.source
            ));
        }
    }

    reenter.sort();
    reenter.dedup();
    if reasons.is_empty() {
        Proof::Proven {
            keys: receipt.keys.clone(),
        }
    } else {
        Proof::NotProven {
            reasons,
            keys_to_reenter: reenter,
        }
    }
}

/// A verified copy of the PhantomChat profile inside the migration backups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileBackup {
    /// `.../backups/migrate-<stamp>-phantomchat-profile[-n]`
    pub dir: PathBuf,
    pub files: usize,
    pub bytes: u64,
    pub created: String,
    /// Entries skipped (symlinks and other non-regular files): never followed.
    pub skipped: Vec<String>,
}

fn fresh_profile_dir(backups_root: &Path, stamp: &str) -> Result<PathBuf, HandoverError> {
    fs::create_dir_all(backups_root).map_err(|e| io_err(backups_root, e))?;
    let base = format!("migrate-{stamp}-phantomchat-profile");
    for n in 1..1000 {
        let name = if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        let dir = backups_root.join(name);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_err(&dir, e)),
        }
    }
    Err(io_err(
        backups_root,
        io::Error::new(io::ErrorKind::AlreadyExists, "no free backup folder name"),
    ))
}

fn collect_files(
    dir: &Path,
    rel: &Path,
    files: &mut Vec<(String, PathBuf)>,
    skipped: &mut Vec<String>,
) -> Result<(), HandoverError> {
    let entries = fs::read_dir(dir).map_err(|e| io_err(dir, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_err(dir, e))?;
        let path = entry.path();
        let rel_path = rel.join(entry.file_name());
        let meta = fs::symlink_metadata(&path).map_err(|e| io_err(&path, e))?;
        let ft = meta.file_type();
        if ft.is_dir() {
            collect_files(&path, &rel_path, files, skipped)?;
        } else if ft.is_file() {
            files.push((rel_path.to_string_lossy().to_string(), path));
        } else {
            skipped.push(rel_path.to_string_lossy().to_string());
        }
    }
    Ok(())
}

/// Copy the profile into `<backups>/migrate-<stamp>-phantomchat-profile`, hash
/// every file, write `manifest.json`, then rehash the copies before returning.
/// The profile itself is left in place.
pub fn backup_profile(
    profile_dir: &Path,
    backups_root: &Path,
    stamp: &str,
    created: &str,
) -> Result<ProfileBackup, HandoverError> {
    let dir = fresh_profile_dir(backups_root, stamp)?;
    let files_dir = dir.join("profile");
    fs::create_dir_all(&files_dir).map_err(|e| io_err(&files_dir, e))?;

    let mut files = Vec::new();
    let mut skipped = Vec::new();
    collect_files(profile_dir, Path::new(""), &mut files, &mut skipped)?;
    files.sort();

    let mut manifest_entries = Vec::new();
    let mut total_bytes = 0u64;
    for (rel, source) in &files {
        let dest = files_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
        }
        let bytes = fs::copy(source, &dest).map_err(|e| io_err(source, e))?;
        let sha256 = read_sha256_file(source).map_err(|e| io_err(source, e))?;
        manifest_entries.push(json!({
            "path": rel,
            "bytes": bytes,
            "sha256": sha256,
        }));
        total_bytes += bytes;
    }

    let manifest = json!({
        "source": profile_dir.display().to_string(),
        "created": created,
        "files": manifest_entries,
        "skipped": skipped,
    });
    let manifest_path = dir.join("manifest.json");
    let mut mf = File::create(&manifest_path).map_err(|e| io_err(&manifest_path, e))?;
    mf.write_all(serde_json::to_string_pretty(&manifest).unwrap().as_bytes())
        .map_err(|e| io_err(&manifest_path, e))?;

    // Rehash every copy before anything may be removed.
    for entry in &manifest_entries {
        let rel = entry["path"].as_str().unwrap_or_default();
        let expected = entry["sha256"].as_str().unwrap_or_default();
        let copy = files_dir.join(rel);
        let found = read_sha256_file(&copy).map_err(|e| io_err(&copy, e))?;
        if found != expected {
            return Err(HandoverError::BackupMismatch {
                path: copy,
                detail: format!("expected sha256 {expected}, got {found}"),
            });
        }
    }

    Ok(ProfileBackup {
        dir,
        files: manifest_entries.len(),
        bytes: total_bytes,
        created: created.to_string(),
        skipped,
    })
}

/// The full S-last c step: verify the hand-over proof, and only when it holds
/// back the profile up and remove it. A failed proof touches nothing.
/// The path (relative to its install dir) of the executable that marks a
/// directory as a PhantomChat Electron install.
pub fn phantomchat_executable_rel() -> &'static str {
    if cfg!(target_os = "macos") {
        "Contents/MacOS/PhantomChat"
    } else if cfg!(windows) {
        "PhantomChat.exe"
    } else {
        "phantomchat"
    }
}

/// The PhantomChat Electron install dirs that really hold the app (the
/// executable marker is present). A directory without it is never treated as
/// an install, so nothing else is ever deleted.
pub fn phantomchat_installs(roots: &Roots) -> Vec<PathBuf> {
    let rel = phantomchat_executable_rel();
    roots
        .phantomchat_app_dirs
        .iter()
        .filter(|dir| dir.join(rel).is_file())
        .cloned()
        .collect()
}

/// The Electron desktop persona store inside the PhantomChat profile:
/// `<userData>/phantombot` is the Electron engine root (`config/`, `data/`,
/// `state/`: personas, `identity.json`, vaults, `memory.sqlite`, tasks, chat
/// keys) — not the three API-key files the receipt covers, and not something
/// the hand-over proof can rebuild.
pub fn desktop_store_dir(profile_dir: &Path) -> PathBuf {
    profile_dir.join(APP_DIR)
}

fn collect_store(
    dir: &Path,
    rel: &Path,
    files: &mut Vec<(String, PathBuf)>,
    dirs: &mut Vec<String>,
) -> Result<(), HandoverError> {
    let entries = fs::read_dir(dir).map_err(|e| io_err(dir, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_err(dir, e))?;
        let path = entry.path();
        let rel_path = rel.join(entry.file_name());
        let meta = fs::symlink_metadata(&path).map_err(|e| io_err(&path, e))?;
        let ft = meta.file_type();
        if ft.is_dir() {
            dirs.push(rel_path.to_string_lossy().to_string());
            collect_store(&path, &rel_path, files, dirs)?;
        } else if ft.is_file() {
            files.push((rel_path.to_string_lossy().to_string(), path));
        } else {
            // A symlink (or anything else) in the store: removing the profile
            // afterwards would destroy whatever it points at. Refuse.
            return Err(io_err(
                &path,
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "not a regular file or directory — refusing to move the desktop persona store",
                ),
            ));
        }
    }
    Ok(())
}

/// Every regular file and directory still present in `from` also exists in
/// `to`, files byte-identical: the signature of a copy that was verified
/// complete while the removal of the original stopped part-way. A symlink or
/// other non-regular entry in `from` answers false — never guess.
fn store_leftovers_are_in_copy(from: &Path, to: &Path) -> bool {
    fn walk(rel: &Path, from: &Path, to: &Path) -> bool {
        let Ok(entries) = fs::read_dir(from.join(rel)) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let child_rel = rel.join(entry.file_name());
            let src = from.join(&child_rel);
            let dst = to.join(&child_rel);
            let Ok(meta) = fs::symlink_metadata(&src) else {
                return false;
            };
            if meta.is_dir() {
                match fs::symlink_metadata(&dst) {
                    Ok(m) if m.is_dir() => {}
                    _ => return false,
                }
                if !walk(&child_rel, from, to) {
                    return false;
                }
            } else if meta.is_file() {
                let Ok(dst_meta) = fs::symlink_metadata(&dst) else {
                    return false;
                };
                if !dst_meta.is_file() || dst_meta.len() != meta.len() {
                    return false;
                }
                let (Ok(a), Ok(b)) = (fs::read(&src), fs::read(&dst)) else {
                    return false;
                };
                if a != b {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }
    match fs::symlink_metadata(from) {
        Ok(meta) if meta.is_dir() => walk(Path::new(""), from, to),
        _ => false,
    }
}

/// Total regular files and bytes under a tree (the relocated store's size).
fn tree_totals(root: &Path) -> Result<(usize, u64), HandoverError> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    collect_store(root, Path::new(""), &mut files, &mut dirs)?;
    let mut bytes = 0u64;
    for (_, path) in &files {
        bytes += fs::metadata(path).map_err(|e| io_err(path, e))?.len();
    }
    Ok((files.len(), bytes))
}

fn copy_store_tree(from: &Path, to: &Path) -> Result<(usize, u64), HandoverError> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    collect_store(from, Path::new(""), &mut files, &mut dirs)?;
    files.sort();
    dirs.sort();
    // Create the tree at the `create_dir*` default first, and mirror the
    // source directory modes LAST (below): the Electron engine creates the
    // store's directories 0700 (`createEngine` in src/engine/engine.ts) and
    // `fs::copy` keeps only file modes, so without the mirror the vaults and
    // `memory.sqlite` in `to` would be readable by other local users — but a
    // read-only source mode (0500) mirrored down first would make every write
    // below it fail with EACCES and refuse a store that is perfectly movable.
    for rel in &dirs {
        let dest = to.join(rel);
        fs::create_dir_all(&dest).map_err(|e| io_err(&dest, e))?;
    }
    let mut manifest: Vec<(String, String)> = Vec::new();
    let mut total_bytes = 0u64;
    for (rel, source) in &files {
        let dest = to.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
        }
        let bytes = fs::copy(source, &dest).map_err(|e| io_err(source, e))?;
        let expected = read_sha256_file(source).map_err(|e| io_err(source, e))?;
        manifest.push((rel.clone(), expected));
        total_bytes += bytes;
    }
    // Rehash every copy from disk before the original may be removed.
    for (rel, expected) in &manifest {
        let copy = to.join(rel);
        let found = read_sha256_file(&copy).map_err(|e| io_err(&copy, e))?;
        if &found != expected {
            return Err(HandoverError::BackupMismatch {
                path: copy.clone(),
                detail: format!("expected sha256 {expected}, got {found}"),
            });
        }
    }
    copy_dir_mode(from, to)?;
    for rel in &dirs {
        copy_dir_mode(&from.join(rel), &to.join(rel))?;
    }
    Ok((manifest.len(), total_bytes))
}

/// Give `dest` a directory's mode on unix, so the store stays owner-only.
#[cfg(unix)]
fn copy_dir_mode(source: &Path, dest: &Path) -> Result<(), HandoverError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::symlink_metadata(source)
        .map_err(|e| io_err(source, e))?
        .permissions()
        .mode();
    fs::set_permissions(dest, fs::Permissions::from_mode(mode)).map_err(|e| io_err(dest, e))
}

#[cfg(not(unix))]
fn copy_dir_mode(_source: &Path, _dest: &Path) -> Result<(), HandoverError> {
    Ok(())
}

/// Move the Electron desktop persona store (`<userData>/phantombot`) to the
/// new desktop app's engine root, proving every byte on the way:
///
///   1. copy every regular file and directory (empty ones included);
///   2. rehash every copy from disk against the source SHA-256;
///   3. only then remove the original subtree.
///
/// `Ok(None)` when the profile holds no store. A non-regular entry in the
/// store is refused (removing the profile would delete what it points at). A
/// failure while copying removes the half-written destination and leaves the
/// source in place; a failure to remove the source keeps the verified copy
/// and returns a [`HandoverError::SourceRemoveFailed`] naming both paths.
pub fn relocate_desktop_store(
    profile_dir: &Path,
    desktop_root: &Path,
) -> Result<Option<Relocated>, HandoverError> {
    let from = desktop_store_dir(profile_dir);
    let meta = match fs::symlink_metadata(&from) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(&from, e)),
    };
    if !meta.is_dir() {
        return Err(io_err(
            &from,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the desktop persona store is not a directory",
            ),
        ));
    }
    if let Some(parent) = desktop_root.parent() {
        fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
    }
    match fs::create_dir(desktop_root) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Err(io_err(
                desktop_root,
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the new desktop engine root already exists",
                ),
            ))
        }
        Err(e) => return Err(io_err(desktop_root, e)),
    }
    match copy_store_tree(&from, desktop_root) {
        Ok((files, bytes)) => match fs::remove_dir_all(&from) {
            Ok(()) => Ok(Some(Relocated {
                from,
                to: desktop_root.to_path_buf(),
                files,
                bytes,
            })),
            Err(e) => {
                // `remove_dir_all` is not atomic: the walk may already have
                // deleted part of the original. The copy is verified and
                // whole, so it stays — never delete either side — and the
                // error names both paths.
                Err(HandoverError::SourceRemoveFailed {
                    source: from,
                    copy: desktop_root.to_path_buf(),
                    detail: e.to_string(),
                })
            }
        },
        Err(e) => {
            let _ = fs::remove_dir_all(desktop_root);
            Err(e)
        }
    }
}

/// The full S-last c step: verify the hand-over proof, and only when it holds
/// back the profile up, remove it, and remove the Electron program itself. A
/// failed proof touches nothing.
pub fn run_handover(
    roots: &Roots,
    stamp: &str,
    created: &str,
) -> Result<HandoverOutcome, HandoverError> {
    let profile_dir = roots.phantomchat_user_data_dir();
    // The keys are not all there is: this profile also holds the page's
    // sign-in and chats, and only the desktop app can prove those moved
    // (`desktop/switch.rs`).
    if profile_dir.join(PAGE_STORAGE_DIR).exists() {
        return Ok(HandoverOutcome::Kept {
            reasons: vec![
                "PhantomChat still holds a sign-in and chats; its own update moves them to \
                 Phantomyard Desktop"
                    .to_owned(),
            ],
            keys_to_reenter: Vec::new(),
        });
    }
    match verify_handover(roots) {
        Proof::NothingToDo => Ok(HandoverOutcome::NoProfile),
        Proof::NotProven {
            reasons,
            keys_to_reenter,
        } => Ok(HandoverOutcome::Kept {
            reasons,
            keys_to_reenter,
        }),
        Proof::Proven { keys } => {
            // The profile holds the Electron desktop persona store
            // (`<userData>/phantombot`). It has to land in the new desktop
            // app's engine root before the profile goes; if that root already
            // exists there is nowhere safe to put it, so nothing is touched.
            let desktop_root = roots.desktop_engine_root();
            let store = desktop_store_dir(&profile_dir);
            let store_present = fs::symlink_metadata(&store).is_ok();
            let root_present = fs::symlink_metadata(&desktop_root).is_ok();
            // A previous run may have copied the store and then failed to
            // finish removing the original (`remove_dir_all` is not atomic,
            // so the original is left part-walked). The verified copy is then
            // the only complete store: accept it when the proof holds against
            // it AND every byte still left in the original is in the copy.
            // Anything else with both present is a real conflict.
            let already_relocated = store_present
                && root_present
                && store_leftovers_are_in_copy(&store, &desktop_root)
                && matches!(
                    verify_handover_across(
                        &profile_dir,
                        &[desktop_root.join("data").join(APP_DIR)]
                    ),
                    Proof::Proven { .. }
                );
            if store_present && root_present && !already_relocated {
                return Ok(HandoverOutcome::StoreConflict {
                    from: store,
                    to: desktop_root,
                });
            }
            let backup =
                backup_profile(&profile_dir, &migrate_backups_root(roots), stamp, created)?;
            let relocated = if already_relocated {
                let (files, bytes) = tree_totals(&desktop_root)?;
                Some(Relocated {
                    from: store,
                    to: desktop_root,
                    files,
                    bytes,
                })
            } else {
                relocate_desktop_store(&profile_dir, &desktop_root)?
            };
            fs::remove_dir_all(&profile_dir).map_err(|e| HandoverError::RemoveFailed {
                path: profile_dir.clone(),
                detail: e.to_string(),
            })?;
            // Only now — proof holds and the profile is backed up — is the
            // Electron program removed. A failure here is reported, not fatal.
            let mut app_removed = Vec::new();
            let mut app_left = Vec::new();
            for install in phantomchat_installs(roots) {
                match fs::remove_dir_all(&install) {
                    Ok(()) => app_removed.push(install),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => app_left.push((install, e.to_string())),
                }
            }
            Ok(HandoverOutcome::Removed {
                backup_dir: backup.dir,
                files: backup.files,
                bytes: backup.bytes,
                keys,
                relocated,
                app_removed,
                app_left,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    const SECRET: [u8; 32] = [7u8; 32];
    const SECRET_HEX: &str = "0707070707070707070707070707070707070707070707070707070707070707";

    /// A persona vault in a persona store's data dir (`<data>/personas/<name>`).
    fn vault_in(data_dir: &Path, persona: &str, rows: &[(&str, &str)]) -> PathBuf {
        let dir = data_dir.join("personas").join(persona);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("identity.json"),
            format!("{{\"nsec\":\"{SECRET_HEX}\"}}"),
        )
        .unwrap();
        let db = Connection::open(dir.join("vault.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE secrets (name TEXT PRIMARY KEY, nonce BLOB NOT NULL, \
             ciphertext BLOB NOT NULL, updated_at TEXT NOT NULL);",
        )
        .unwrap();
        drop(db);
        let vault = Vault::open_existing(&dir, &SECRET).unwrap();
        for (name, value) in rows {
            vault.set(name, value).unwrap();
        }
        dir
    }

    /// A persona vault in the desktop persona store inside the profile.
    fn persona_vault(profile_dir: &Path, persona: &str, rows: &[(&str, &str)]) -> PathBuf {
        vault_in(&desktop_store_data_dir(profile_dir), persona, rows)
    }

    /// The PhantomChat Electron profile directory for `roots`, created.
    fn profile(roots: &Roots) -> PathBuf {
        let dir = roots.phantomchat_user_data_dir();
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_receipt(profile_dir: &Path, receipt: Value) {
        fs::write(
            profile_dir.join(HANDOVER_FILE),
            serde_json::to_string_pretty(&receipt).unwrap(),
        )
        .unwrap();
    }

    fn entry(persona: &str, name: &str, plaintext: &str, encrypted: &str) -> Value {
        json!({
            "persona": persona,
            "name": name,
            "sha256": sha256_hex(plaintext.as_bytes()),
            "encrypted_sha256": sha256_hex(encrypted.as_bytes()),
        })
    }

    #[test]
    fn nothing_without_a_profile() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        assert_eq!(verify_handover(&roots), Proof::NothingToDo);
        assert_eq!(
            run_handover(&roots, "20261221-000000", "2026-12-21T00:00:00.000Z").unwrap(),
            HandoverOutcome::NoProfile
        );
    }

    #[test]
    fn a_profile_with_page_storage_is_not_removed() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        write_receipt(
            &profile_dir,
            json!({"version": 1, "complete": true, "keys": []}),
        );
        fs::create_dir(profile_dir.join(PAGE_STORAGE_DIR)).unwrap();
        assert!(matches!(
            run_handover(&roots, "s", "c").unwrap(),
            HandoverOutcome::Kept { .. }
        ));
        assert!(profile_dir.is_dir());
        fs::remove_dir(profile_dir.join(PAGE_STORAGE_DIR)).unwrap();
        assert!(matches!(
            run_handover(&roots, "s", "c").unwrap(),
            HandoverOutcome::Removed { .. }
        ));
    }

    #[test]
    fn no_receipt_keeps_the_profile() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        fs::write(profile_dir.join("Preferences"), "{}").unwrap();
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => {
                assert!(reasons[0].contains(HANDOVER_FILE), "{reasons:?}")
            }
            other => panic!("expected NotProven, got {other:?}"),
        }
        assert!(matches!(
            run_handover(&roots, "s", "c").unwrap(),
            HandoverOutcome::Kept { .. }
        ));
        assert!(profile_dir.is_dir());
    }

    #[test]
    fn incomplete_receipt_keeps_the_profile() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        persona_vault(
            &profile_dir,
            "robbie",
            &[("PHANTOMBOT_JEV_API_KEY", "sk-live")],
        );
        fs::write(
            profile_dir.join(DECISION_MODEL_FILE),
            "{\"key\":\"ZW5jcnlwdGVk\"}",
        )
        .unwrap();
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": false,
                "error": "the OS keychain is locked",
                "keys": [entry("robbie", "PHANTOMBOT_JEV_API_KEY", "sk-live", "ZW5jcnlwdGVk")]
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => {
                assert!(
                    reasons.iter().any(|r| r.contains("not complete")),
                    "{reasons:?}"
                );
                assert!(
                    reasons.iter().any(|r| r.contains("keychain is locked")),
                    "{reasons:?}"
                );
            }
            other => panic!("expected NotProven, got {other:?}"),
        }
    }

    #[test]
    fn a_proven_handover_backs_up_and_removes_the_profile() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        persona_vault(
            &profile_dir,
            "robbie",
            &[("PHANTOMBOT_JEV_API_KEY", "sk-live"), ("A", "one")],
        );
        fs::write(
            profile_dir.join(DECISION_MODEL_FILE),
            "{\"key\":\"ZGVjaXNpb24=\"}",
        )
        .unwrap();
        fs::write(profile_dir.join(EMBEDDINGS_FILE), "{\"key\":\"ZW1iZWQ=\"}").unwrap();
        fs::write(profile_dir.join(VOICE_MODELS_FILE), b"voice-bytes").unwrap();
        fs::create_dir_all(profile_dir.join("Local Storage")).unwrap();
        fs::write(profile_dir.join("Local Storage").join("chat.ldb"), b"chats").unwrap();
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [
                    entry("robbie", "PHANTOMBOT_JEV_API_KEY", "sk-live", "ZGVjaXNpb24="),
                    entry("robbie", "PHANTOMBOT_EMBED_API_KEY", "sk-embed", "ZW1iZWQ="),
                    entry("robbie", "PHANTOMBOT_VOICE_TTS_API_KEY", "sk-tts", "voice-bytes"),
                ]
            }),
        );
        // The two other keys land in the vault too.
        let dir = desktop_store_data_dir(&profile_dir)
            .join("personas")
            .join("robbie");
        let vault = Vault::open_existing(&dir, &SECRET).unwrap();
        vault.set("PHANTOMBOT_EMBED_API_KEY", "sk-embed").unwrap();
        vault.set("PHANTOMBOT_VOICE_TTS_API_KEY", "sk-tts").unwrap();

        match run_handover(&roots, "20261221-120000", "2026-12-21T12:00:00.000Z").unwrap() {
            HandoverOutcome::Removed {
                backup_dir,
                files,
                bytes,
                keys,
                relocated,
                app_removed,
                app_left,
            } => {
                assert_eq!(keys.len(), 3);
                assert!(
                    relocated.is_some(),
                    "the desktop store moved with the hand-over"
                );
                assert!(app_removed.is_empty(), "no Electron app in a temp home");
                assert!(app_left.is_empty());
                assert!(!profile_dir.exists());
                assert!(files >= 5);
                assert!(bytes > 0);
                let manifest: Value = serde_json::from_str(
                    &fs::read_to_string(backup_dir.join("manifest.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(manifest["files"].as_array().unwrap().len(), files);
                let copied = backup_dir
                    .join("profile")
                    .join("Local Storage")
                    .join("chat.ldb");
                assert_eq!(fs::read(copied).unwrap(), b"chats");
            }
            other => panic!("expected Removed, got {other:?}"),
        }
    }

    fn proven_setup(home: &Path) -> (Roots, PathBuf) {
        let roots = Roots::under(home);
        let profile_dir = profile(&roots);
        persona_vault(
            &profile_dir,
            "robbie",
            &[("PHANTOMBOT_JEV_API_KEY", "sk-live")],
        );
        fs::write(
            profile_dir.join(DECISION_MODEL_FILE),
            "{\"key\":\"ZW5jcnlwdGVk\"}",
        )
        .unwrap();
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [entry("robbie", "PHANTOMBOT_JEV_API_KEY", "sk-live", "ZW5jcnlwdGVk")]
            }),
        );
        (roots, profile_dir)
    }

    fn fake_electron_install(roots: &Roots) -> PathBuf {
        let install = roots.phantomchat_app_dirs[0].clone();
        let exe = install.join(phantomchat_executable_rel());
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "electron app").unwrap();
        fs::write(install.join("resources.pak"), "x").unwrap();
        install
    }

    #[test]
    fn a_proven_handover_removes_the_electron_program_too() {
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        let install = fake_electron_install(&roots);
        assert_eq!(phantomchat_installs(&roots), vec![install.clone()]);

        match run_handover(&roots, "20261221-120000", "2026-12-21T12:00:00.000Z").unwrap() {
            HandoverOutcome::Removed {
                app_removed,
                app_left,
                ..
            } => {
                assert_eq!(app_removed, vec![install.clone()]);
                assert!(app_left.is_empty());
            }
            other => panic!("expected Removed, got {other:?}"),
        }
        assert!(!install.exists(), "the Electron program is removed");
        assert!(!profile_dir.exists());
    }

    #[test]
    fn an_unproven_handover_leaves_the_electron_program_installed() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        fs::write(profile_dir.join("Preferences"), "{}").unwrap();
        let install = fake_electron_install(&roots);

        assert!(matches!(
            run_handover(&roots, "s", "c").unwrap(),
            HandoverOutcome::Kept { .. }
        ));
        assert!(install.join(phantomchat_executable_rel()).is_file());
        assert!(profile_dir.is_dir());
    }

    #[test]
    fn a_directory_without_the_executable_marker_is_not_an_electron_install() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let dir = roots.phantomchat_app_dirs[0].clone();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("readme.txt"), "not the app").unwrap();
        assert!(phantomchat_installs(&roots).is_empty());

        let (_, _) = proven_setup(t.path());
        match run_handover(&roots, "20261221-120000", "2026-12-21T12:00:00.000Z").unwrap() {
            HandoverOutcome::Removed {
                app_removed,
                app_left,
                ..
            } => {
                assert!(app_removed.is_empty());
                assert!(app_left.is_empty());
            }
            other => panic!("expected Removed, got {other:?}"),
        }
        assert!(
            dir.join("readme.txt").is_file(),
            "a foreign dir is untouched"
        );
    }

    #[test]
    fn a_wrong_plaintext_digest_keeps_the_profile_and_names_the_key() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        persona_vault(
            &profile_dir,
            "robbie",
            &[("PHANTOMBOT_JEV_API_KEY", "sk-OTHER")],
        );
        fs::write(
            profile_dir.join(DECISION_MODEL_FILE),
            "{\"key\":\"ZGVjaXNpb24=\"}",
        )
        .unwrap();
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [entry("robbie", "PHANTOMBOT_JEV_API_KEY", "sk-live", "ZGVjaXNpb24=")]
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven {
                reasons,
                keys_to_reenter,
            } => {
                assert_eq!(keys_to_reenter, vec!["PHANTOMBOT_JEV_API_KEY"]);
                assert!(reasons[0].contains("does not match"), "{reasons:?}");
            }
            other => panic!("expected NotProven, got {other:?}"),
        }
        assert!(profile_dir.is_dir());
    }

    #[test]
    fn a_missing_vault_row_keeps_the_profile() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        persona_vault(&profile_dir, "robbie", &[("UNRELATED", "x")]);
        fs::write(
            profile_dir.join(DECISION_MODEL_FILE),
            "{\"key\":\"ZGVjaXNpb24=\"}",
        )
        .unwrap();
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [entry("robbie", "PHANTOMBOT_JEV_API_KEY", "sk-live", "ZGVjaXNpb24=")]
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven {
                reasons,
                keys_to_reenter,
            } => {
                assert_eq!(keys_to_reenter, vec!["PHANTOMBOT_JEV_API_KEY"]);
                assert!(
                    reasons[0].contains("is not in persona robbie"),
                    "{reasons:?}"
                );
            }
            other => panic!("expected NotProven, got {other:?}"),
        }
    }

    #[test]
    fn an_uncovered_encrypted_original_keeps_the_profile() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        persona_vault(
            &profile_dir,
            "robbie",
            &[("PHANTOMBOT_JEV_API_KEY", "sk-live")],
        );
        fs::write(
            profile_dir.join(DECISION_MODEL_FILE),
            "{\"key\":\"ZGVjaXNpb24=\"}",
        )
        .unwrap();
        // A second key file the receipt never mentions.
        fs::write(profile_dir.join(EMBEDDINGS_FILE), "{\"key\":\"ZW1iZWQ=\"}").unwrap();
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [entry("robbie", "PHANTOMBOT_JEV_API_KEY", "sk-live", "ZGVjaXNpb24=")]
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => {
                assert!(
                    reasons.iter().any(|r| r.contains(EMBEDDINGS_FILE)),
                    "{reasons:?}"
                )
            }
            other => panic!("expected NotProven, got {other:?}"),
        }
    }

    #[test]
    fn a_keyless_original_recorded_by_digest_needs_no_key_row() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        persona_vault(&profile_dir, "robbie", &[]);
        fs::write(profile_dir.join(VOICE_MODELS_FILE), b"voice-bytes-no-key").unwrap();
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [],
                "keyless": [{
                    "source": VOICE_MODELS_FILE,
                    "encrypted_sha256": sha256_hex(b"voice-bytes-no-key"),
                }],
            }),
        );
        assert_eq!(verify_handover(&roots), Proof::Proven { keys: Vec::new() });
    }

    #[test]
    fn a_keyless_entry_with_a_stale_digest_or_another_source_still_keeps_the_profile() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        persona_vault(&profile_dir, "robbie", &[]);
        fs::write(profile_dir.join(VOICE_MODELS_FILE), b"voice-bytes-current").unwrap();
        // Digest of some earlier file: the voice original changed since.
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [],
                "keyless": [{
                    "source": VOICE_MODELS_FILE,
                    "encrypted_sha256": sha256_hex(b"voice-bytes-earlier"),
                }],
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => {
                assert!(
                    reasons.iter().any(|r| r.contains(VOICE_MODELS_FILE)),
                    "{reasons:?}"
                )
            }
            other => panic!("expected NotProven, got {other:?}"),
        }
        // The right digest but the wrong source names nothing in this profile.
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [],
                "keyless": [{
                    "source": EMBEDDINGS_FILE,
                    "encrypted_sha256": sha256_hex(b"voice-bytes-current"),
                }],
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => {
                assert!(
                    reasons.iter().any(|r| r.contains(VOICE_MODELS_FILE)),
                    "{reasons:?}"
                )
            }
            other => panic!("expected NotProven, got {other:?}"),
        }
    }

    #[test]
    fn malformed_receipt_versions_and_entries_are_rejected() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        persona_vault(&profile_dir, "robbie", &[]);
        fs::write(profile_dir.join(HANDOVER_FILE), "{not json").unwrap();
        assert!(matches!(verify_handover(&roots), Proof::NotProven { .. }));

        write_receipt(
            &profile_dir,
            json!({"version": 2, "complete": true, "keys": []}),
        );
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => assert!(reasons[0].contains("version 2")),
            other => panic!("expected NotProven, got {other:?}"),
        }

        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [{"persona": "robbie", "name": "X", "sha256": "abc"}]
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => {
                assert!(reasons[0].contains("missing persona/name"), "{reasons:?}")
            }
            other => panic!("expected NotProven, got {other:?}"),
        }

        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [],
                "keyless": [{"source": VOICE_MODELS_FILE}]
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => {
                assert!(
                    reasons[0].contains("missing source/encrypted_sha256"),
                    "{reasons:?}"
                )
            }
            other => panic!("expected NotProven, got {other:?}"),
        }

        // An empty source is malformed, not an unnamed blob.
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [],
                "keyless": [{"source": "", "encrypted_sha256": sha256_hex(b"x")}]
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => {
                assert!(
                    reasons[0].contains("keyless entry 0 is malformed"),
                    "{reasons:?}"
                )
            }
            other => panic!("expected NotProven, got {other:?}"),
        }

        // A non-hex encrypted_sha256 is malformed too.
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [],
                "keyless": [{"source": VOICE_MODELS_FILE, "encrypted_sha256": "not-hex"}]
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven { reasons, .. } => {
                assert!(
                    reasons[0].contains("keyless entry 0 is malformed"),
                    "{reasons:?}"
                )
            }
            other => panic!("expected NotProven, got {other:?}"),
        }
    }

    #[test]
    fn the_backup_refuses_to_reuse_a_folder_and_keeps_symlinks_out() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        fs::write(profile_dir.join("Preferences"), "{}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("/etc/passwd", profile_dir.join("link")).unwrap();
        }
        let backups = t.path().join("backups");
        let first = backup_profile(&profile_dir, &backups, "20261221-120000", "c1").unwrap();
        let second = backup_profile(&profile_dir, &backups, "20261221-120000", "c2").unwrap();
        assert_ne!(first.dir, second.dir);
        assert_eq!(first.files, 1);
        #[cfg(unix)]
        assert_eq!(first.skipped, vec!["link".to_string()]);
        assert!(!first.dir.join("profile").join("link").exists());
    }

    // --- the Electron desktop persona store moves with the profile --------

    /// `<userData>/phantombot`: the Electron engine root the profile holds.
    fn write_desktop_store(profile_dir: &Path) {
        let store = desktop_store_dir(profile_dir);
        for (rel, bytes) in [
            (
                "config/config.toml",
                b"default_persona = \"robbie\"\n".as_slice(),
            ),
            ("data/memory.sqlite", b"SQLite format 3\0".as_slice()),
            (
                "data/personas/robbie/identity.json",
                b"{\"nsec\":\"x\"}".as_slice(),
            ),
            ("state/phantombot/engine.lock", b"12345".as_slice()),
        ] {
            let path = store.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
        }
        // An empty directory must survive the move too.
        fs::create_dir_all(store.join("data/personas/lena")).unwrap();
    }

    #[test]
    fn a_proven_handover_relocates_the_desktop_persona_store() {
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        write_desktop_store(&profile_dir);
        let store = desktop_store_dir(&profile_dir);
        let dest = roots.desktop_engine_root();
        assert!(store.is_dir());
        assert!(!dest.exists());

        match run_handover(&roots, "20261221-120000", "2026-12-21T12:00:00.000Z").unwrap() {
            HandoverOutcome::Removed { relocated, .. } => {
                let r = relocated.expect("the store was relocated");
                assert_eq!(r.from, store);
                assert_eq!(r.to, dest);
                assert_eq!(r.files, 6);
                assert!(r.bytes > 0);
            }
            other => panic!("expected Removed, got {other:?}"),
        }
        assert!(!store.exists(), "the store left the profile");
        assert!(!profile_dir.exists());
        assert_eq!(
            fs::read(dest.join("config/config.toml")).unwrap(),
            b"default_persona = \"robbie\"\n"
        );
        assert_eq!(
            fs::read(dest.join("data/personas/robbie/identity.json")).unwrap(),
            b"{\"nsec\":\"x\"}"
        );
        assert_eq!(
            fs::read(dest.join("data/memory.sqlite")).unwrap(),
            b"SQLite format 3\0"
        );
        assert!(
            dest.join("data/personas/lena").is_dir(),
            "empty directories are preserved"
        );
    }

    #[test]
    fn an_existing_desktop_engine_root_refuses_and_removes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        write_desktop_store(&profile_dir);
        let store = desktop_store_dir(&profile_dir);
        let dest = roots.desktop_engine_root();
        fs::create_dir_all(dest.join("config")).unwrap();
        fs::write(dest.join("config/config.toml"), b"existing root").unwrap();
        let install = fake_electron_install(&roots);

        match run_handover(&roots, "20261221-120000", "2026-12-21T12:00:00.000Z").unwrap() {
            HandoverOutcome::StoreConflict { from, to } => {
                assert_eq!(from, store);
                assert_eq!(to, dest);
            }
            other => panic!("expected StoreConflict, got {other:?}"),
        }
        assert!(profile_dir.is_dir(), "the profile is kept");
        assert!(
            store.join("data/memory.sqlite").is_file(),
            "the store is intact"
        );
        assert_eq!(
            fs::read(dest.join("config/config.toml")).unwrap(),
            b"existing root",
            "the existing root is never merged over"
        );
        assert!(
            install.join(phantomchat_executable_rel()).is_file(),
            "the Electron program stays installed"
        );
        // and nothing was backed up either
        assert!(
            !super::super::backup::migrate_backups_root(&roots).exists(),
            "no backup was taken"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_in_the_desktop_store_refuses_the_move() {
        use std::os::unix::fs::symlink;
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        write_desktop_store(&profile_dir);
        let store = desktop_store_dir(&profile_dir);
        symlink("/etc/hostname", store.join("data/link")).unwrap();

        let err = run_handover(&roots, "20261221-120000", "2026-12-21T12:00:00.000Z").unwrap_err();
        assert!(err.to_string().contains("refusing to move"), "{err}");
        assert!(profile_dir.is_dir(), "the profile is kept");
        assert!(store.is_dir(), "the store is untouched");
        assert!(
            !roots.desktop_engine_root().exists(),
            "the half-made destination is removed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_relocated_store_keeps_the_owner_only_directory_modes() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        let store = desktop_store_dir(&profile_dir);
        let data_dir = store.join("data");
        for dir in [store.clone(), data_dir.clone()] {
            let owner_only = fs::Permissions::from_mode(0o700);
            fs::set_permissions(dir, owner_only).unwrap();
        }
        fs::write(data_dir.join("memory.sqlite"), b"db").unwrap();
        let dest = roots.desktop_engine_root();
        let mode = |p: &Path| {
            let m = fs::symlink_metadata(p).unwrap().permissions().mode();
            m & 0o777
        };
        let rels = [
            "",
            "data",
            "data/phantombot",
            "data/phantombot/personas",
            "data/phantombot/personas/robbie",
        ];
        // The move removes the source, so read its modes first.
        let mut before = Vec::new();
        for rel in rels {
            before.push(mode(&store.join(rel)));
        }

        let moved = relocate_desktop_store(&profile_dir, &dest).unwrap();
        assert!(moved.is_some(), "the store moved");

        assert_eq!(mode(&dest), 0o700, "the engine root keeps its 0700 mode");
        assert_eq!(
            mode(&dest.join("data")),
            0o700,
            "the store's data dir is not widened to 0755"
        );
        for (rel, was) in rels.iter().zip(before) {
            assert_eq!(
                mode(&dest.join(rel)),
                was,
                "directory mode of {rel:?} is mirrored"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_source_removal_keeps_the_verified_copy() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        let store = desktop_store_dir(&profile_dir);
        fs::write(store.join("data").join("memory.sqlite"), b"db").unwrap();
        let dest = roots.desktop_engine_root();
        // A profile dir with no write bit: the store's entries go, the store
        // dir itself cannot be unlinked -> remove_dir_all fails mid-walk.
        fs::set_permissions(&profile_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let err = relocate_desktop_store(&profile_dir, &dest).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("the verified copy is kept"), "{msg}");
        assert!(msg.contains(dest.to_str().unwrap()), "{msg}");
        let vault = dest
            .join("data")
            .join("phantombot")
            .join("personas")
            .join("robbie")
            .join("vault.sqlite");
        assert!(vault.is_file(), "the verified copy is not deleted");
        assert_eq!(
            fs::read(dest.join("data").join("memory.sqlite")).unwrap(),
            b"db"
        );

        fs::set_permissions(&profile_dir, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_failed_source_removal_resumes_from_the_verified_copy() {
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        write_desktop_store(&profile_dir);
        let store = desktop_store_dir(&profile_dir);
        let dest = roots.desktop_engine_root();
        fs::create_dir_all(&dest).unwrap();
        copy_store_tree(&store, &dest).unwrap();
        // `remove_dir_all` stopped part-way: part of the original is gone,
        // the verified copy is whole, the receipt and blobs stay.
        fs::remove_file(store.join("data/memory.sqlite")).unwrap();
        fs::remove_file(store.join("config/config.toml")).unwrap();

        match run_handover(&roots, "20261221-120000", "2026-12-21T12:00:00.000Z").unwrap() {
            HandoverOutcome::Removed {
                relocated: Some(relocated),
                ..
            } => {
                assert_eq!(relocated.to, dest);
                assert!(relocated.files >= 3, "{relocated:?}");
            }
            other => panic!("expected Removed with the resumed copy, got {other:?}"),
        }
        assert!(!profile_dir.exists(), "the leftover profile is gone");
        assert_eq!(
            fs::read(dest.join("data/memory.sqlite")).unwrap(),
            b"SQLite format 3\0",
            "the verified copy is untouched"
        );
        assert!(dest.join("state/phantombot/engine.lock").is_file());
    }

    #[test]
    fn a_leftover_not_in_the_copy_is_still_a_conflict() {
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        write_desktop_store(&profile_dir);
        let store = desktop_store_dir(&profile_dir);
        let dest = roots.desktop_engine_root();
        fs::create_dir_all(&dest).unwrap();
        copy_store_tree(&store, &dest).unwrap();
        // A file the copy does not hold: never assume the destination is the
        // relocated store.
        fs::create_dir_all(store.join("state/new")).unwrap();
        fs::write(store.join("state/new/chat-keys.json"), b"k").unwrap();

        match run_handover(&roots, "20261221-120000", "2026-12-21T12:00:00.000Z").unwrap() {
            HandoverOutcome::StoreConflict { from, to } => {
                assert_eq!(from, store);
                assert_eq!(to, dest);
            }
            other => panic!("expected StoreConflict, got {other:?}"),
        }
        assert!(profile_dir.is_dir(), "the profile is kept");
    }

    #[test]
    fn the_relocated_store_proves_the_handover_after_the_original_is_gone() {
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        let store = desktop_store_dir(&profile_dir);
        let dest = roots.desktop_engine_root();
        fs::create_dir_all(&dest).unwrap();
        copy_store_tree(&store, &dest).unwrap();
        fs::remove_dir_all(&store).unwrap();

        match verify_handover(&roots) {
            Proof::Proven { keys } => assert_eq!(keys.len(), 1),
            other => panic!("expected Proven from the relocated store, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_store_directory_is_copied_before_its_mode_is_mirrored() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let (roots, profile_dir) = proven_setup(t.path());
        write_desktop_store(&profile_dir);
        let store = desktop_store_dir(&profile_dir);
        let dest = roots.desktop_engine_root();
        // A store directory with no write bit (an older profile, a restored
        // backup): the files inside must still copy. Mirroring the source
        // directory mode before the files are in place fails with EACCES
        // half-way through a store that is perfectly readable.
        let locked = store.join("data/personas/lena");
        fs::write(locked.join("locked.txt"), b"kept").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();

        let err = relocate_desktop_store(&profile_dir, &dest)
            .expect_err("the read-only directory also keeps the source from being removed");
        assert!(
            matches!(err, HandoverError::SourceRemoveFailed { .. }),
            "the copy itself succeeded; the removal is what failed: {err}"
        );
        assert_eq!(
            fs::read(dest.join("data/personas/lena/locked.txt")).unwrap(),
            b"kept",
            "a file inside a read-only directory was copied"
        );
        assert_eq!(
            fs::read(dest.join("data/memory.sqlite")).unwrap(),
            b"SQLite format 3\0"
        );
        let mode = fs::symlink_metadata(dest.join("data/personas/lena"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o500, "the directory's own mode is mirrored");

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(
            dest.join("data/personas/lena"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }

    #[test]
    fn no_desktop_store_means_nothing_to_relocate() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        let dest = roots.desktop_engine_root();
        assert_eq!(relocate_desktop_store(&profile_dir, &dest).unwrap(), None);
        assert!(!dest.exists(), "no destination is created for nothing");
    }

    #[test]
    fn a_key_only_in_the_standalone_store_does_not_prove_the_handover() {
        let t = tempfile::tempdir().unwrap();
        let roots = Roots::under(t.path());
        let profile_dir = profile(&roots);
        // The standalone phantombot store holds the key, the desktop store
        // the hand-over writes into does not.
        vault_in(
            &roots.app_data_dir(),
            "robbie",
            &[("PHANTOMBOT_JEV_API_KEY", "sk-live")],
        );
        fs::write(
            profile_dir.join(DECISION_MODEL_FILE),
            "{\"key\":\"ZW5jcnlwdGVk\"}",
        )
        .unwrap();
        write_receipt(
            &profile_dir,
            json!({
                "version": 1,
                "complete": true,
                "keys": [entry("robbie", "PHANTOMBOT_JEV_API_KEY", "sk-live", "ZW5jcnlwdGVk")]
            }),
        );
        match verify_handover(&roots) {
            Proof::NotProven {
                reasons,
                keys_to_reenter,
            } => {
                assert_eq!(keys_to_reenter, vec!["PHANTOMBOT_JEV_API_KEY"]);
                assert!(
                    reasons[0].contains("is not in persona robbie"),
                    "{reasons:?}"
                );
            }
            other => panic!("expected NotProven, got {other:?}"),
        }
    }
}
