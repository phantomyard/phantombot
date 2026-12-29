//! The embeddable engine (`src/engine/engine.ts`): one application's phantoms,
//! config, vaults and memory under a root it owns. The desktop app is that
//! application.
//!
//! Every call is synchronous and may touch the disk or the network, so an async
//! caller runs it on a blocking thread. [`Engine::run`] puts the call inside
//! this engine's scope, where all paths resolve under the root and never in the
//! host's own phantombot install.
//!
//! Here so far: opening a root, `personas.*`, and per persona `configure`,
//! `settings*`, `brain`, `brainCheck`, `platformModels`, `secrets.*`, `memory.*`, `turn`,
//! `askJson`, `decide` and `phantomchat.*`.

mod configure;
pub mod dispatch;
mod memory;
mod persona;
pub mod phantomchat;
pub mod settings;
mod turn;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

use serde_json::{json, Map, Value};

pub use persona::{NativeBrainInfo, Persona};
pub use turn::{EngineEvent, StructuredResult, Tools, TurnOptions, TurnResult};

use crate::{
    config::{self, Config},
    engine_errors::{EngineError, EngineErrorCode},
    engine_scope::{run_in_engine_scope, EngineScope, LogSink},
    js, log, paths,
    persona_cli::{apply_persona, CreatePersonaInput},
    persona_default::{
        heal_default_persona_if_broken, list_persona_dirs, write_autostart_mode,
        write_autostart_personas, write_default_persona,
    },
    persona_template::PersonaTone,
    run_lock::{acquire_run_lock, LockHandle},
    tui::gate::valid_persona_name,
    turn::native_agent_dir::native_agent_dir,
};

type Result<T> = std::result::Result<T, EngineError>;

const NAME_RULE: &str = "persona names are lowercase letters, digits, '-' or '_'";

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::new(EngineErrorCode::InvalidArgument, message)
}

fn write_failed(message: impl Into<String>) -> EngineError {
    EngineError::new(EngineErrorCode::WriteFailed, message)
}

/// A failure TypeScript lets through as a plain `Error`.
fn internal(e: impl std::fmt::Display) -> EngineError {
    EngineError::new(EngineErrorCode::Internal, e.to_string())
}

fn about(code: EngineErrorCode, message: impl Into<String>, details: Value) -> EngineError {
    let details = details.as_object().cloned().unwrap_or_default();
    EngineError::with_details(code, message, details)
}

fn not_found(name: &str) -> EngineError {
    about(
        EngineErrorCode::PersonaNotFound,
        format!("persona '{name}' does not exist"),
        json!({"name": name}),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn closed() -> EngineError {
    EngineError::new(EngineErrorCode::EngineClosed, "engine is closed")
}

/// `Engine`.
pub struct Engine {
    root: PathBuf,
    scope: EngineScope,
    lock: Mutex<LockHandle>,
    active: Arc<turn::Active>,
    deleting: Mutex<BTreeSet<String>>,
    /// One per persona, held while its files change. TypeScript has a single
    /// thread; here two calls could otherwise interleave a read and a write of
    /// one config.toml, or write into a directory that is being deleted.
    writes: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    channels: Mutex<BTreeMap<String, Arc<phantomchat::Channel>>>,
    channel_host: OnceLock<Arc<phantomchat::ChannelHost>>,
    /// Runs every turn instead of the configured chain.
    #[cfg(test)]
    harnesses: Mutex<Option<Vec<Arc<dyn crate::turn::harness::Harness>>>>,
}

impl Engine {
    /// `createEngine({ root, log })`: open an engine on `root`, creating it.
    /// Fails with `invalid_root` or `root_locked`. Without a `log_sink` log
    /// lines go where the host sends them.
    pub fn open(root: &str, log_sink: Option<LogSink>) -> Result<Engine> {
        if js::trim(root).is_empty() || !Path::new(root).is_absolute() {
            return Err(about(
                EngineErrorCode::InvalidRoot,
                "root must be an absolute path",
                json!({"root": root}),
            ));
        }
        let base = paths::resolve(root);
        let root = PathBuf::from(&base);
        let home = |name: &str| root.join(name).to_string_lossy().into_owned();
        let scope = EngineScope {
            config_home: home("config"),
            data_home: home("data"),
            state_home: home("state"),
            log_sink,
            persona: None,
        };
        for dir in [&scope.config_home, &scope.data_home, &scope.state_home] {
            create_private_dir(Path::new(dir)).map_err(|e| {
                about(
                    EngineErrorCode::InvalidRoot,
                    format!("cannot create root: {e}"),
                    json!({"root": base}),
                )
            })?;
        }
        let path = Path::new(&scope.state_home).join("phantombot/engine.lock");
        let lock = acquire_run_lock(&path).map_err(|held| {
            let pid = held
                .pid
                .map_or("unknown".to_string(), |pid| pid.to_string());
            about(
                EngineErrorCode::RootLocked,
                format!("root is already owned by another engine (pid {pid})"),
                json!({"root": base, "pid": held.pid}),
            )
        })?;
        Ok(Engine {
            root,
            scope,
            lock: Mutex::new(lock),
            active: Arc::default(),
            deleting: Mutex::default(),
            writes: Mutex::default(),
            channels: Mutex::default(),
            channel_host: OnceLock::new(),
            #[cfg(test)]
            harnesses: Mutex::default(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Cancel the running turns and channels, wait for them to unwind, and release the root.
    /// Later calls fail with `engine_closed`.
    pub fn close(&self) {
        if self.active.close() {
            self.active.stop_all();
            lock(&self.lock).release();
        }
    }

    pub fn closed(&self) -> bool {
        self.active.closed()
    }

    fn assert_open(&self) -> Result<()> {
        if self.closed() {
            return Err(closed());
        }
        Ok(())
    }

    /// Run `f` inside this engine's scope. With `persona`, the scope also says
    /// whose work it is, so a harness started for it draws that persona's vault.
    pub fn run<T>(&self, persona: Option<&str>, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.assert_open()?;
        let mut scope = self.scope.clone();
        scope.persona = persona.map(str::to_owned);
        run_in_engine_scope(scope, f)
    }

    /// [`Self::run`] while no other call changes this persona's files.
    fn change<T>(&self, persona: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let gate = lock(&self.writes)
            .entry(persona.to_owned())
            .or_default()
            .clone();
        let _held = lock(&gate);
        self.run(Some(persona), f)
    }

    /// `engine.persona(name)`: a handle. Existence is checked on use.
    pub fn persona(&self, name: &str) -> Result<Persona<'_>> {
        self.assert_open()?;
        if !valid_persona_name(name) {
            return Err(about(
                EngineErrorCode::PersonaNotFound,
                NAME_RULE,
                json!({"name": name}),
            ));
        }
        Ok(Persona::new(self, name))
    }

    /// `personas.list()`.
    pub fn personas(&self) -> Result<Vec<String>> {
        self.run(None, || Ok(list_persona_dirs(&load(None)?)))
    }

    /// `personas.exists(name)`.
    pub fn persona_exists(&self, name: &str) -> Result<bool> {
        self.run(None, || {
            Ok(valid_persona_name(name) && load(None)?.personas_dir.join(name).exists())
        })
    }

    /// `personas.create(name, options)`. `options` is the app's JSON:
    /// `identity`, `tone`, `expertise`, `owner`, `hardRules`, `soul`.
    pub fn create_persona(&self, name: &str, options: &Map<String, Value>) -> Result<()> {
        self.assert_open()?;
        if !valid_persona_name(name) {
            return Err(about(
                EngineErrorCode::InvalidArgument,
                format!("{NAME_RULE}, starting with a letter or digit"),
                json!({"name": name}),
            ));
        }
        let input = create_input(name, options)?;
        self.change(name, || {
            let config = load(None)?;
            if config.personas_dir.join(name).exists() {
                return Err(about(
                    EngineErrorCode::PersonaExists,
                    format!("persona '{name}' already exists"),
                    json!({"name": name}),
                ));
            }
            apply_persona(&config, &input).map_err(internal)?;
            Ok(())
        })
    }

    /// `personas.delete(name)`: remove a persona for good: its directory
    /// (identity, vault, config, memory files), its search index and every row
    /// it owns in the memory database. Its channel is stopped and its running turns
    /// are cancelled first.
    /// Its npub cannot be recovered. `false` when there was no such persona.
    pub fn delete_persona(&self, name: &str) -> Result<bool> {
        if !valid_persona_name(name) {
            return Err(about(
                EngineErrorCode::InvalidArgument,
                NAME_RULE,
                json!({"name": name}),
            ));
        }
        self.assert_open()?;
        if !lock(&self.deleting).insert(name.to_owned()) {
            return Err(about(
                EngineErrorCode::InvalidArgument,
                format!("persona '{name}' is already being deleted"),
                json!({"name": name}),
            ));
        }
        let _done = Deleting { engine: self, name };
        self.drop_channel(name);
        // Its turns would write rows for a persona about to vanish.
        self.active.stop_persona(name);
        self.change(name, || delete_files(name))
    }
}

/// Ends the "being deleted" mark, also when the delete panics.
struct Deleting<'a> {
    engine: &'a Engine,
    name: &'a str,
}

impl Drop for Deleting<'_> {
    fn drop(&mut self) {
        lock(&self.engine.deleting).remove(self.name);
    }
}

fn load(persona: Option<&str>) -> Result<Config> {
    config::load(persona).map_err(internal)
}

/// Owner-only: the tree holds the vaults and the memory database.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn create_input(name: &str, options: &Map<String, Value>) -> Result<CreatePersonaInput> {
    let text = |key: &str| match options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(format!("{key} must be a string"))),
    };
    // An empty SOUL.md would load silently as "no soul".
    let soul = match options.get("soul") {
        None => None,
        Some(Value::String(s)) if !js::trim(s).is_empty() => Some(s.clone()),
        Some(_) => return Err(invalid("soul must be non-empty markdown when given")),
    };
    let tone = match text("tone")? {
        None => PersonaTone::Professional,
        Some(tone) => PersonaTone::parse(&tone)
            .ok_or_else(|| invalid("tone must be blunt, professional, casual, warm or playful"))?,
    };
    let expertise = match options.get("expertise") {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(list) => serde_json::from_value(list.clone()).ok(),
    };
    Ok(CreatePersonaInput {
        name: name.to_owned(),
        identity: text("identity")?.unwrap_or_else(|| format!("a phantom called {name}")),
        tone,
        expertise: expertise.ok_or_else(|| invalid("expertise must be a list of strings"))?,
        owner: text("owner")?,
        hard_rules: text("hardRules")?.unwrap_or_default(),
        greeting: String::new(),
        set_default: false,
        soul,
    })
}

fn warn(message: &str, persona: &str, path: Option<&Path>, error: impl std::fmt::Display) {
    let mut fields = vec![("persona", json!(persona))];
    if let Some(path) = path {
        fields.push(("path", json!(path.to_string_lossy())));
    }
    fields.push(("error", json!(error.to_string())));
    log::warn(message, &fields);
}

/// `rm(path, { recursive: true, force: true })`.
fn remove(path: &Path) -> io::Result<()> {
    let gone = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) => Err(e),
    };
    match gone {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn delete_files(name: &str) -> Result<bool> {
    let mut config = load(None)?;
    let dir = config.personas_dir.join(name);
    if !dir.exists() {
        return Ok(false);
    }
    let failed =
        |e: &dyn std::fmt::Display| write_failed(format!("cannot delete persona '{name}': {e}"));
    // All or nothing. A recursive delete can stop halfway (on Windows, at a file
    // some handle holds open) and leave a listed persona without an identity. So
    // the directory is first renamed out of the personas dir, in one step that
    // Windows refuses while anything inside is open: if it fails nothing was
    // touched, and the delete can be retried.
    let trash = config
        .personas_dir
        .parent()
        .unwrap_or(&config.personas_dir)
        .join(".deleted-personas");
    let tomb = trash.join(format!("{name}-{}", js::now_ms() as u64));
    fs::create_dir_all(&trash)
        .and_then(|()| fs::rename(&dir, &tomb))
        .map_err(|e| failed(&e))?;
    let rows = crate::memory::store::open(&config.memory_db_path)
        .and_then(|store| store.delete_persona(name));
    if let Err(e) = rows {
        // Its rows are still there: put the directory back.
        if let Err(restore) = fs::rename(&tomb, &dir) {
            let message = "persona delete: could not restore the persona dir";
            warn(message, name, Some(&tomb), restore);
        }
        return Err(failed(&e));
    }
    // The persona is gone from here on. What is left over is logged, never
    // reported: a second delete would answer `false`.
    for path in [crate::memory::index_path(name), tomb] {
        if let Err(e) = remove(&path) {
            let message = "persona delete: could not remove leftover files";
            warn(message, name, Some(&path), e);
        }
    }
    prune_debris(&mut config, name);
    Ok(true)
}

/// What outlives a persona's directory: the host's default persona, its native
/// agent dir (never the shared `pi-native/agent`, which other personas still
/// migrate from) and its autostart entries. Each is written only when it names
/// this persona: rewriting config.toml drops the owner's comments.
fn prune_debris(config: &mut Config, name: &str) {
    if config.default_persona.to_lowercase() == name.to_lowercase() {
        // The startup heal picks the successor; with nobody left it writes
        // nothing, and the field is cleared.
        let healed = heal_default_persona_if_broken(config, &mut |_| {}, None);
        let cleared = healed.and_then(|successor| match successor {
            None => write_default_persona(None),
            Some(_) => Ok(()),
        });
        if let Err(e) = cleared {
            let message = "persona delete: could not clear default_persona";
            warn(message, name, None, e);
        }
    }
    let agent = native_agent_dir(&paths::xdg_data_home(), Some(name));
    if let Err(e) = agent.parent().map_or(Ok(()), remove) {
        let message = "persona delete: could not remove the native agent dir";
        warn(message, name, None, e);
    }
    let mut autostart = config.autostart_personas.clone().unwrap_or_default();
    let mut pruned = Ok(());
    if autostart.iter().any(|n| n == name) {
        autostart.retain(|n| n != name);
        pruned = write_autostart_personas(config, &autostart).map(|_| ());
    }
    let modes = config.autostart_modes.as_ref();
    if pruned.is_ok() && modes.is_some_and(|modes| modes.contains_key(name)) {
        pruned = write_autostart_mode(config, name, None);
    }
    if let Err(e) = pruned {
        let message = "persona delete: could not prune the autostart roster";
        warn(message, name, None, e);
    }
}

#[cfg(test)]
mod tests;
