//! Editor connector auto-registration — `src/connectors/acp/autoInstall.ts`
//! (R6 of #861).
//!
//! Detects which supported editors are present on the machine and registers
//! phantombot into each one's settings — idempotently, and with hard error
//! isolation so it can NEVER break phantombot's startup. Two callers wire this
//! in (see run.ts and doctor.ts):
//!   - startup — fire-and-forget right after the listener is up.
//!   - doctor — repairs/registers on demand and, with --no-repair, just reports
//!     drift so the wiring is diagnosable.
//!
//! Idempotency is the whole game: we only WRITE when phantombot is missing
//! from the editor's settings, or registered under a different binary path.
//! When the registration already points at this exact binary we touch nothing.
//!
//! Detection is "the editor's detection dir exists" (the settings file's
//! parent dir by default). That keeps us from creating config dirs for editors
//! the user doesn't have installed.
//!
//! The flow is pure over the injected [`EditorSpec`] / [`VscodeReconcileHooks`]
//! seams so the reconcile loop, the result mapping and the proposed-API
//! gating all run without a real editor, a real `code` CLI or the dev box's
//! real `~/.vscode/argv.json`.
//!
//! The installer modules this file wires together (`acp_install` #974,
//! `acp_install_vscode` #975, `acp_install_opencode` #977,
//! `acp_vscode_argv` #972) are merged; the outcome types the two mapping
//! functions consume are still mirrored here with the same shapes and bridged
//! at the seam, and `known_editors()` now constructs the four real specs.

use std::fs;
use std::path::Path;

/// `WriteSink` from `src/lib/io.ts` — capture in tests, silent by default.
pub trait WriteSink {
    fn write(&mut self, text: &str);
}

/// Closure shapes for the editor seams (aliased so the structs stay readable).
pub type ReconcileEditorFn<'a> =
    Box<dyn Fn(&mut ReconcileCtx<'_>) -> Result<EditorConnectorResult, String> + 'a>;
pub type SettingsPathFn<'a> = Box<dyn Fn() -> Result<String, String> + 'a>;
pub type DetectionDirFn<'a> = Box<dyn Fn(&str) -> String + 'a>;
pub type CurrentCommandFn<'a> = Box<dyn Fn(&str) -> Result<Option<String>, String> + 'a>;
pub type InstallFn<'a> =
    Box<dyn Fn(&str, &mut dyn WriteSink, &mut dyn WriteSink) -> Result<i32, String> + 'a>;
pub type VscodeResultFn<'a> = Box<dyn Fn() -> VscodeInstallResult + 'a>;
pub type ArgvStepFn<'a> = Box<dyn Fn(Option<&str>) -> ProposedApiResult + 'a>;
pub type InstallOpencodeFn<'a> = Box<dyn Fn(&str, bool) -> InstallOpencodeResult + 'a>;

/// A sink that drops everything — keeps reconcile silent on stdout/stderr.
pub struct SilentSink;

impl WriteSink for SilentSink {
    fn write(&mut self, _text: &str) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorConnectorAction {
    /// Editor not installed on this machine — nothing to do.
    NotDetected,
    /// Already registered with this exact binary path — no write.
    Current,
    /// Was absent; we wrote the registration.
    Registered,
    /// Was registered under a different binary path; we rewrote it.
    Updated,
    /// Needs (re)registration but repair was off — reported, not written.
    Stale,
    /// A failure (e.g. unparseable settings ⇒ data-loss guard aborted).
    Error,
}

impl EditorConnectorAction {
    pub fn as_str(self) -> &'static str {
        match self {
            EditorConnectorAction::NotDetected => "not-detected",
            EditorConnectorAction::Current => "current",
            EditorConnectorAction::Registered => "registered",
            EditorConnectorAction::Updated => "updated",
            EditorConnectorAction::Stale => "stale",
            EditorConnectorAction::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorConnectorResult {
    pub editor: String,
    pub action: EditorConnectorAction,
    pub settings_path: String,
    pub error: Option<String>,
    /// VS Code only. Whether our side-loaded extension is allow-listed for the
    /// proposed chat APIs it declares, via `~/.vscode/argv.json`. Orthogonal
    /// to `action`: the extension can be installed and current while still
    /// lacking the allow-list entry, in which case it silently degrades to the
    /// `@phantombot` participant instead of a native chat session. `None` for
    /// editors where the concept doesn't apply.
    pub proposed_api: Option<ProposedApiStatus>,
    /// Detail for a `proposed_api: Some(Error)`.
    pub proposed_api_error: Option<String>,
}

impl EditorConnectorResult {
    fn simple(editor: &str, action: EditorConnectorAction, settings_path: &str) -> Self {
        Self {
            editor: editor.to_string(),
            action,
            settings_path: settings_path.to_string(),
            error: None,
            proposed_api: None,
            proposed_api_error: None,
        }
    }

    fn failed(editor: &str, settings_path: &str, error: String) -> Self {
        Self {
            editor: editor.to_string(),
            action: EditorConnectorAction::Error,
            settings_path: settings_path.to_string(),
            error: Some(error),
            proposed_api: None,
            proposed_api_error: None,
        }
    }
}

/// The `ProposedApiStatus` vocabulary from `vscodeArgv.ts` (#972).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposedApiStatus {
    /// Extension id already allow-listed — nothing written.
    Current,
    /// We added the id (repair mode). VS Code must restart to pick it up.
    Enabled,
    /// Missing, and repair was off — reported, not written.
    Stale,
    /// Unparseable argv.json, or a filesystem failure. Nothing written.
    Error,
}

impl ProposedApiStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ProposedApiStatus::Current => "current",
            ProposedApiStatus::Enabled => "enabled",
            ProposedApiStatus::Stale => "stale",
            ProposedApiStatus::Error => "error",
        }
    }
}

/// Mirror of `ProposedApiResult` (`vscodeArgv.ts` #972).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedApiResult {
    pub status: ProposedApiStatus,
    pub argv_path: String,
    pub error: Option<String>,
}

/// Mirror of `VscodeInstallAction` (`installVscode.ts` #975).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VscodeInstallAction {
    NotDetected,
    Current,
    Installed,
    Updated,
    Reinstalled,
    Error,
}

/// Mirror of the `VscodeInstallResult` fields this module reads (#975).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VscodeInstallResult {
    pub code: i32,
    pub action: VscodeInstallAction,
    pub code_command: Option<String>,
    pub message: String,
}

/// Mirror of `OpencodeInstallAction` (`installOpencode.ts` #977).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpencodeInstallAction {
    NotDetected,
    Current,
    Registered,
    Updated,
    Error,
}

/// Mirror of the `InstallOpencodeResult` fields this module reads (#977).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOpencodeResult {
    pub code: i32,
    pub action: OpencodeInstallAction,
    pub config_path: String,
    pub message: String,
}

/// One supported editor. Kept tiny + data-driven so the reconcile loop below
/// is editor-agnostic.
///
/// Two shapes of editor, both error-isolated by the loop:
///
///   1. SETTINGS editors (Zed, JetBrains) — phantombot registers itself by
///      merging a key into the editor's settings.json. The loop owns the
///      detect → compare(binaryPath) → write idempotency.
///
///   2. SELF-DRIVEN editors (VS Code, OpenCode) — no settings-only
///      registration; they own their own detect → version-compare → install
///      logic and return a ready `EditorConnectorResult`. `reconcile` takes
///      precedence; when present the loop just calls it (still isolated).
///
/// Every closure returns `Result<_, String>`: an `Err` is the TS `throw` the
/// loop catches and turns into an `error` result for that editor alone.
pub struct EditorSpec<'a> {
    pub id: String,
    pub reconcile: Option<ReconcileEditorFn<'a>>,
    /// Resolve this editor's settings.json path. (settings editors)
    pub settings_path: Option<SettingsPathFn<'a>>,
    /// Directory whose existence signals the editor is present. (settings editors)
    pub detection_dir: Option<DetectionDirFn<'a>>,
    /// Read the phantombot command currently registered, if any. (settings editors)
    pub current_command: Option<CurrentCommandFn<'a>>,
    /// Perform the idempotent registration write. Returns a 0/1 code.
    /// (settings editors)
    pub install: Option<InstallFn<'a>>,
}

impl<'a> EditorSpec<'a> {
    /// A bare spec — all closures absent (an "incomplete settings editor").
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            reconcile: None,
            settings_path: None,
            detection_dir: None,
            current_command: None,
            install: None,
        }
    }
}

/// What a self-driven editor's `reconcile` closure receives.
pub struct ReconcileCtx<'a> {
    pub repair: bool,
    pub out: &'a mut dyn WriteSink,
    pub err: &'a mut dyn WriteSink,
    /// Absolute path to the phantombot binary (same one settings editors get).
    pub binary_path: &'a str,
}

/// U+FEFF, the UTF-8 BOM as a character (mirrors `jsoncBom.ts`).
const BOM: &str = "\u{FEFF}";

fn split_bom(text: &str) -> (&'static str, &str) {
    match text.strip_prefix(BOM) {
        Some(body) => (BOM, body),
        None => ("", text),
    }
}

/// Strip `//` and `/* … */` comments and trailing commas so `serde_json` can
/// read a JSONC settings file the way jsonc-parser's tolerant `parse` reads it.
/// `None` when the input ends inside a string, a string is unterminated, or a
/// block comment is never closed (jsonc-parser would return a best-effort
/// value or undefined; the installer re-parses with error collection and
/// aborts safely either way).
fn strip_jsonc(input: &str) -> Option<String> {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut out: Vec<char> = Vec::with_capacity(n);
    let mut i = 0;
    let mut in_str = false;
    let mut escaped = false;
    while i < n {
        let c = chars[i];
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < n && chars[i + 1] == '/' {
            i += 2;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < n && chars[i + 1] == '*' {
            i += 2;
            let mut closed = false;
            while i + 1 < n {
                if chars[i] == '*' && chars[i + 1] == '/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return None;
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    if in_str {
        return None;
    }
    // Second pass: drop a comma that is followed (past whitespace) by `}` or
    // `]`, skipping string contents so `"a,}"` is never touched.
    let m = out.len();
    let mut cleaned = String::with_capacity(m);
    let mut in_str = false;
    let mut escaped = false;
    for (idx, &ch) in out.iter().enumerate() {
        if in_str {
            cleaned.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        if ch == '"' {
            in_str = true;
            cleaned.push(ch);
            continue;
        }
        if ch == ',' {
            let mut j = idx + 1;
            while j < m && out[j].is_whitespace() {
                j += 1;
            }
            if j < m && (out[j] == '}' || out[j] == ']') {
                continue;
            }
        }
        cleaned.push(ch);
    }
    Some(cleaned)
}

/// Best-effort read of `agent_servers.Phantombot.command` from a JSONC ACP
/// settings file. Both Zed (settings.json) and JetBrains (~/.jetbrains/acp.json)
/// use this exact shape, so they share one reader.
///
/// Tolerant parse (comments + trailing commas). On a malformed file this
/// returns `None`; the installer re-parses with error collection and aborts
/// safely, so we never risk data loss here. BOM-prefixed (Windows-written)
/// files must still read (#709).
pub fn read_agent_server_command(settings_path: &str) -> Option<String> {
    let raw = fs::read_to_string(settings_path).ok()?;
    let (_, body) = split_bom(&raw);
    let cleaned = strip_jsonc(body)?;
    let parsed: serde_json::Value = serde_json::from_str(&cleaned).ok()?;
    let cmd = parsed
        .get("agent_servers")?
        .get("Phantombot")?
        .get("command")?;
    cmd.as_str().map(str::to_string)
}

/// Map an installVscode/checkVscode result onto the shared
/// EditorConnectorResult vocabulary so VS Code shows up in `doctor` exactly
/// like Zed. There's no settings file, so `settings_path` carries the
/// resolved `code` CLI (or "" when not detected) for a useful diagnostic line.
///
/// In REPAIR mode the result came from installVscode (work was done):
/// `installed` → registered, `updated` → updated. In REPORT-ONLY mode the
/// result came from checkVscode (no work done): `installed`/`updated` both
/// mean "drift that a repair would fix" → reported as `stale` so doctor flags
/// it without claiming we changed anything.
pub fn vscode_result_to_connector(r: &VscodeInstallResult, repair: bool) -> EditorConnectorResult {
    let settings_path = r.code_command.clone().unwrap_or_default();
    match r.action {
        VscodeInstallAction::NotDetected => EditorConnectorResult::simple(
            "vscode",
            EditorConnectorAction::NotDetected,
            &settings_path,
        ),
        VscodeInstallAction::Current => {
            EditorConnectorResult::simple("vscode", EditorConnectorAction::Current, &settings_path)
        }
        VscodeInstallAction::Installed => EditorConnectorResult::simple(
            "vscode",
            if repair {
                EditorConnectorAction::Registered
            } else {
                EditorConnectorAction::Stale
            },
            &settings_path,
        ),
        VscodeInstallAction::Updated => EditorConnectorResult::simple(
            "vscode",
            if repair {
                EditorConnectorAction::Updated
            } else {
                EditorConnectorAction::Stale
            },
            &settings_path,
        ),
        // A forced re-lay over an already-current version (orphan heal). In
        // repair mode that's work done → surface as "updated"; report-only can't
        // produce it (checkVscode never forces), but map it defensively.
        VscodeInstallAction::Reinstalled => EditorConnectorResult::simple(
            "vscode",
            if repair {
                EditorConnectorAction::Updated
            } else {
                EditorConnectorAction::Stale
            },
            &settings_path,
        ),
        VscodeInstallAction::Error => {
            EditorConnectorResult::failed("vscode", &settings_path, r.message.clone())
        }
    }
}

/// The impure halves of a VS Code reconcile, injectable so the GATING logic
/// below is unit-testable without a real `code` CLI and — critically — without
/// writing the dev box's real `~/.vscode/argv.json`.
///
/// The argv closures receive the resolved `code` CLI (when there is one) so
/// the allow-list lands in the SAME distribution we installed the extension
/// into rather than in whatever `.vscode` happens to sit in `$HOME`.
pub struct VscodeReconcileHooks<'a> {
    pub install: VscodeResultFn<'a>,
    pub check: VscodeResultFn<'a>,
    pub ensure_argv: ArgvStepFn<'a>,
    pub check_argv: ArgvStepFn<'a>,
}

/// Installing the .vsix is only HALF of a working VS Code integration: the
/// extension declares proposed chat APIs that stable VS Code withholds unless
/// the extension id is allow-listed in `~/.vscode/argv.json`. Reconcile both,
/// in that order.
///
/// The argv.json step is GATED on the extension step having actually found VS
/// Code. When `code` isn't on the box (`not-detected`) or the install itself
/// failed (`error`), we don't go creating a `~/.vscode/argv.json` for an
/// editor the user may not even have — the same "never provision what wasn't
/// asked for" rule the settings-model editors enforce via `detection_dir`.
///
/// The CLI the extension step actually resolved is threaded into the argv
/// step, so we allow-list the extension in the SAME distribution we installed
/// it into.
pub fn reconcile_vscode(repair: bool, hooks: &VscodeReconcileHooks<'_>) -> EditorConnectorResult {
    let result = if repair {
        (hooks.install)()
    } else {
        (hooks.check)()
    };
    let mut connector = vscode_result_to_connector(&result, repair);
    if connector.action == EditorConnectorAction::NotDetected
        || connector.action == EditorConnectorAction::Error
    {
        return connector;
    }
    let code_command = result.code_command.as_deref().filter(|s| !s.is_empty());
    let argv = if repair {
        (hooks.ensure_argv)(code_command)
    } else {
        (hooks.check_argv)(code_command)
    };
    connector.proposed_api = Some(argv.status);
    if let Some(err) = argv.error.filter(|e| !e.is_empty()) {
        connector.proposed_api_error = Some(err);
    }
    connector
}

/// The VS Code editor spec: self-driven, owns its detect → version-check →
/// install flow through [`reconcile_vscode`].
pub fn vscode_editor_spec<'a>(hooks: VscodeReconcileHooks<'a>) -> EditorSpec<'a> {
    let mut spec = EditorSpec::new("vscode");
    spec.reconcile = Some(Box::new(move |ctx| {
        Ok(reconcile_vscode(ctx.repair, &hooks))
    }));
    spec
}

/// Map an installOpencode result onto the shared EditorConnectorResult
/// vocabulary so OpenCode shows up in `doctor` exactly like Zed. In REPORT-ONLY
/// mode (`repair: false`) the installer writes nothing and reports the drift as
/// `stale`, so doctor flags it without claiming we changed anything.
pub fn opencode_result_to_connector(
    r: &InstallOpencodeResult,
    repair: bool,
) -> EditorConnectorResult {
    match r.action {
        OpencodeInstallAction::NotDetected => {
            EditorConnectorResult::simple("opencode", EditorConnectorAction::NotDetected, "")
        }
        OpencodeInstallAction::Current => EditorConnectorResult::simple(
            "opencode",
            EditorConnectorAction::Current,
            &r.config_path,
        ),
        OpencodeInstallAction::Registered => EditorConnectorResult::simple(
            "opencode",
            if repair {
                EditorConnectorAction::Registered
            } else {
                EditorConnectorAction::Stale
            },
            &r.config_path,
        ),
        OpencodeInstallAction::Updated => EditorConnectorResult::simple(
            "opencode",
            if repair {
                EditorConnectorAction::Updated
            } else {
                EditorConnectorAction::Stale
            },
            &r.config_path,
        ),
        OpencodeInstallAction::Error => {
            EditorConnectorResult::failed("opencode", &r.config_path, r.message.clone())
        }
    }
}

/// The OpenCode editor spec: self-driven, runs the injected installer (given
/// the phantombot binary path and the repair flag, it resolves the persona
/// list + config path and returns its result) and maps that result.
pub fn opencode_editor_spec<'a>(install: InstallOpencodeFn<'a>) -> EditorSpec<'a> {
    let mut spec = EditorSpec::new("opencode");
    spec.reconcile = Some(Box::new(move |ctx| {
        let result = install(ctx.binary_path, ctx.repair);
        Ok(opencode_result_to_connector(&result, ctx.repair))
    }));
    spec
}

/// Build a settings-model editor spec (Zed, JetBrains): the loop owns
/// detect → compare(binary_path) → write idempotency; the closures supply the
/// paths, the current-command reader and the installer.
pub struct SettingsEditorHooks<'a> {
    pub settings_path: SettingsPathFn<'a>,
    pub detection_dir: DetectionDirFn<'a>,
    pub current_command: CurrentCommandFn<'a>,
    pub install: InstallFn<'a>,
}

pub fn settings_editor_spec<'a>(id: &str, hooks: SettingsEditorHooks<'a>) -> EditorSpec<'a> {
    let mut spec = EditorSpec::new(id);
    spec.settings_path = Some(hooks.settings_path);
    spec.detection_dir = Some(hooks.detection_dir);
    spec.current_command = Some(hooks.current_command);
    spec.install = Some(hooks.install);
    spec
}

/// Detect supported editors and bring each one's phantombot registration in
/// line with `binary_path`. Per-editor isolation means one editor's failure
/// never affects the others, and the function as a whole never panics — safe
/// to call fire-and-forget from startup.
///
/// `out`/`err` default to silent sinks (installer chatter is suppressed: this
/// is a background/diagnostic path; `doctor --json` must emit ONLY JSON on
/// stdout).
pub fn reconcile_editor_connectors(
    binary_path: &str,
    repair: bool,
    editors: &[EditorSpec<'_>],
    mut out: Option<&mut dyn WriteSink>,
    mut err: Option<&mut dyn WriteSink>,
) -> Vec<EditorConnectorResult> {
    let mut silent_out = SilentSink;
    let mut silent_err = SilentSink;
    let mut results: Vec<EditorConnectorResult> = Vec::with_capacity(editors.len());

    for editor in editors {
        // Self-driven editors own their whole detect → version-check → install
        // flow and return a ready result. Still isolated, but they never use
        // the settings-file machinery below.
        if let Some(reconcile) = &editor.reconcile {
            let out_ref: &mut dyn WriteSink = match out.as_mut() {
                Some(r) => &mut **r,
                None => &mut silent_out,
            };
            let err_ref: &mut dyn WriteSink = match err.as_mut() {
                Some(r) => &mut **r,
                None => &mut silent_err,
            };
            let mut ctx = ReconcileCtx {
                repair,
                out: out_ref,
                err: err_ref,
                binary_path,
            };
            match reconcile(&mut ctx) {
                Ok(r) => results.push(r),
                Err(e) => results.push(EditorConnectorResult::failed(&editor.id, "", e)),
            }
            continue;
        }

        // ── Settings-model editors (Zed, JetBrains) from here down. ──
        let (
            Some(settings_path_fn),
            Some(detection_dir_fn),
            Some(current_command_fn),
            Some(install_fn),
        ) = (
            editor.settings_path.as_ref(),
            editor.detection_dir.as_ref(),
            editor.current_command.as_ref(),
            editor.install.as_ref(),
        )
        else {
            results.push(EditorConnectorResult::failed(
                &editor.id,
                "",
                format!(
                    "editor \"{}\" is neither reconcile-driven nor a complete settings editor",
                    editor.id
                ),
            ));
            continue;
        };

        let settings_path = match settings_path_fn() {
            Ok(p) => p,
            Err(e) => {
                results.push(EditorConnectorResult::failed(&editor.id, "", e));
                continue;
            }
        };

        // Detection: only touch editors actually present on this machine.
        if !Path::new(&detection_dir_fn(&settings_path)).exists() {
            results.push(EditorConnectorResult::simple(
                &editor.id,
                EditorConnectorAction::NotDetected,
                &settings_path,
            ));
            continue;
        }

        let current = match current_command_fn(&settings_path) {
            Ok(c) => c,
            Err(e) => {
                results.push(EditorConnectorResult::failed(&editor.id, &settings_path, e));
                continue;
            }
        };
        if current.as_deref() == Some(binary_path) {
            results.push(EditorConnectorResult::simple(
                &editor.id,
                EditorConnectorAction::Current,
                &settings_path,
            ));
            continue;
        }

        let was_registered = current.is_some();

        if !repair {
            // Report-only mode (doctor --no-repair): surface the drift, write nothing.
            results.push(EditorConnectorResult::simple(
                &editor.id,
                EditorConnectorAction::Stale,
                &settings_path,
            ));
            continue;
        }

        let out_ref: &mut dyn WriteSink = match out.as_mut() {
            Some(r) => &mut **r,
            None => &mut silent_out,
        };
        let err_ref: &mut dyn WriteSink = match err.as_mut() {
            Some(r) => &mut **r,
            None => &mut silent_err,
        };
        let code = match install_fn(binary_path, out_ref, err_ref) {
            Ok(c) => c,
            Err(e) => {
                results.push(EditorConnectorResult::failed(&editor.id, &settings_path, e));
                continue;
            }
        };
        if code != 0 {
            // installZed aborts (code 1) on an unparseable settings file rather
            // than risk clobbering it — that's a real WARN, not a silent failure.
            results.push(EditorConnectorResult::failed(
                &editor.id,
                &settings_path,
                "settings file not parseable as JSONC — left untouched".to_string(),
            ));
            continue;
        }
        results.push(EditorConnectorResult::simple(
            &editor.id,
            if was_registered {
                EditorConnectorAction::Updated
            } else {
                EditorConnectorAction::Registered
            },
            &settings_path,
        ));
    }

    results
}

/// True if a result represents a state an operator should be warned about.
///
/// A missing proposed-api allow-list counts: the extension is installed but
/// runs degraded, which is precisely the failure mode nobody notices.
/// `enabled` does NOT count — we just fixed it (though VS Code needs a
/// restart to see it).
pub fn editor_connector_broken(r: &EditorConnectorResult) -> bool {
    matches!(
        r.action,
        EditorConnectorAction::Error | EditorConnectorAction::Stale
    ) || matches!(
        r.proposed_api,
        Some(ProposedApiStatus::Error) | Some(ProposedApiStatus::Stale)
    )
}

// ─── KNOWN_EDITORS (filled: the installer modules are merged) ──────────────

/// Separator-agnostic `dirname` for the editors' `detectionDir`: the settings
/// file's parent, which is what `dirname(settingsPath)` gives TypeScript for
/// every path a settings editor resolves.
fn path_dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let trimmed = if trimmed.is_empty() && path.starts_with('/') {
        "/"
    } else if trimmed.is_empty() {
        path
    } else {
        trimmed
    };
    match trimmed.rfind(['/', '\\']) {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(pos) => trimmed[..pos].to_string(),
    }
}

/// Bridge the real installer result types (the modules this file wires
/// together) onto the mirrors the reconcile loop consumes.
fn vscode_result_from_installer(
    r: &crate::acp_install_vscode::VscodeInstallResult,
) -> VscodeInstallResult {
    VscodeInstallResult {
        code: r.code,
        action: match r.action {
            crate::acp_install_vscode::VscodeInstallAction::NotDetected => {
                VscodeInstallAction::NotDetected
            }
            crate::acp_install_vscode::VscodeInstallAction::Current => VscodeInstallAction::Current,
            crate::acp_install_vscode::VscodeInstallAction::Installed => {
                VscodeInstallAction::Installed
            }
            crate::acp_install_vscode::VscodeInstallAction::Updated => VscodeInstallAction::Updated,
            crate::acp_install_vscode::VscodeInstallAction::Reinstalled => {
                VscodeInstallAction::Reinstalled
            }
            crate::acp_install_vscode::VscodeInstallAction::Error => VscodeInstallAction::Error,
        },
        code_command: r.code_command.clone(),
        message: r.message.clone(),
    }
}

fn proposed_api_from_argv(r: &crate::acp_vscode_argv::ProposedApiResult) -> ProposedApiResult {
    ProposedApiResult {
        status: match r.status {
            crate::acp_vscode_argv::ProposedApiStatus::Current => ProposedApiStatus::Current,
            crate::acp_vscode_argv::ProposedApiStatus::Enabled => ProposedApiStatus::Enabled,
            crate::acp_vscode_argv::ProposedApiStatus::Stale => ProposedApiStatus::Stale,
            crate::acp_vscode_argv::ProposedApiStatus::Error => ProposedApiStatus::Error,
        },
        argv_path: r.argv_path.clone(),
        error: r.error.clone(),
    }
}

fn opencode_result_from_installer(
    r: &crate::acp_install_opencode::InstallOpencodeResult,
) -> InstallOpencodeResult {
    InstallOpencodeResult {
        code: r.code,
        action: match r.action {
            crate::acp_install_opencode::OpencodeInstallAction::NotDetected => {
                OpencodeInstallAction::NotDetected
            }
            crate::acp_install_opencode::OpencodeInstallAction::Current => {
                OpencodeInstallAction::Current
            }
            crate::acp_install_opencode::OpencodeInstallAction::Registered => {
                OpencodeInstallAction::Registered
            }
            crate::acp_install_opencode::OpencodeInstallAction::Updated => {
                OpencodeInstallAction::Updated
            }
            crate::acp_install_opencode::OpencodeInstallAction::Error => {
                OpencodeInstallAction::Error
            }
        },
        config_path: r.config_path.clone(),
        message: r.message.clone(),
    }
}

/// Bridges this module's [`WriteSink`] onto the installer modules' own
/// `WriteSink` trait (same one-method shape).
struct InstallerSink<'a>(&'a mut dyn WriteSink);

impl crate::acp_install::WriteSink for InstallerSink<'_> {
    fn write(&mut self, text: &str) {
        self.0.write(text);
    }
}

fn zed_editor_spec() -> EditorSpec<'static> {
    settings_editor_spec(
        "zed",
        SettingsEditorHooks {
            settings_path: Box::new(|| Ok(crate::acp_install::default_zed_settings_path())),
            detection_dir: Box::new(path_dirname),
            current_command: Box::new(|p| Ok(read_agent_server_command(p))),
            install: Box::new(|binary_path, out, err| {
                let mut out_sink = InstallerSink(out);
                let mut err_sink = InstallerSink(err);
                crate::acp_install::install_zed(crate::acp_install::InstallZedOptions {
                    settings_path: None,
                    binary_path: binary_path.to_string(),
                    out: Some(&mut out_sink),
                    err: Some(&mut err_sink),
                })
                .map(|r| r.code)
            }),
        },
    )
}

fn jetbrains_editor_spec() -> EditorSpec<'static> {
    settings_editor_spec(
        "jetbrains",
        SettingsEditorHooks {
            settings_path: Box::new(|| Ok(crate::acp_install::default_jetbrains_config_path())),
            detection_dir: Box::new(path_dirname),
            current_command: Box::new(|p| Ok(read_agent_server_command(p))),
            install: Box::new(|binary_path, out, err| {
                let mut out_sink = InstallerSink(out);
                let mut err_sink = InstallerSink(err);
                crate::acp_install::install_jetbrains(crate::acp_install::InstallJetbrainsOptions {
                    config_path: None,
                    binary_path: binary_path.to_string(),
                    out: Some(&mut out_sink),
                    err: Some(&mut err_sink),
                })
                .map(|r| r.code)
            }),
        },
    )
}

fn vscode_spec() -> EditorSpec<'static> {
    vscode_editor_spec(VscodeReconcileHooks {
        install: Box::new(|| {
            vscode_result_from_installer(&crate::acp_install_vscode::install_vscode(
                crate::acp_install_vscode::InstallVscodeOptions::default(),
            ))
        }),
        check: Box::new(|| {
            vscode_result_from_installer(&crate::acp_install_vscode::check_vscode(
                crate::acp_install_vscode::InstallVscodeOptions::default(),
            ))
        }),
        ensure_argv: Box::new(|code_command| {
            proposed_api_from_argv(&crate::acp_vscode_argv::ensure_proposed_api(
                &crate::acp_vscode_argv::ProposedApiOptions {
                    code_command,
                    ..Default::default()
                },
            ))
        }),
        check_argv: Box::new(|code_command| {
            proposed_api_from_argv(&crate::acp_vscode_argv::check_proposed_api(
                &crate::acp_vscode_argv::ProposedApiOptions {
                    code_command,
                    ..Default::default()
                },
            ))
        }),
    })
}

fn opencode_spec() -> EditorSpec<'static> {
    opencode_editor_spec(Box::new(|binary_path, repair| {
        let personas = crate::acp_install_opencode::persona_model_names(
            &crate::config::load::resolve_personas_dir_sync(),
        );
        let r = crate::acp_install_opencode::install_opencode(
            crate::acp_install_opencode::InstallOpencodeOptions {
                binary_path,
                personas: Some(&personas),
                repair: Some(repair),
                ..Default::default()
            },
        );
        opencode_result_from_installer(&r)
    }))
}

/// `KNOWN_EDITORS` (`autoInstall.ts`): every editor phantombot knows how to
/// register itself into, wired to the real installer modules — Zed,
/// JetBrains (settings-model editors), VS Code and OpenCode (self-driven).
///
/// This is the `known_editors()` follow-up the module header promised: the
/// merged installer modules (`acp_install` #974, `acp_install_vscode` #975,
/// `acp_install_opencode` #977, `acp_vscode_argv` #972) are called through
/// the adapter functions above.
pub fn known_editors() -> Vec<EditorSpec<'static>> {
    vec![
        zed_editor_spec(),
        jetbrains_editor_spec(),
        vscode_spec(),
        opencode_spec(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use tempfile::TempDir;

    const BIN: &str = "/home/dev/.local/bin/phantombot";

    fn vscode_result(
        action: VscodeInstallAction,
        code_command: Option<&str>,
        message: &str,
    ) -> VscodeInstallResult {
        VscodeInstallResult {
            code: 0,
            action,
            code_command: code_command.map(str::to_string),
            message: message.to_string(),
        }
    }

    fn opencode_result(
        action: OpencodeInstallAction,
        config_path: &str,
        message: &str,
    ) -> InstallOpencodeResult {
        InstallOpencodeResult {
            code: 0,
            action,
            config_path: config_path.to_string(),
            message: message.to_string(),
        }
    }

    /// A Zed-shaped editor pointed at a temp settings file: registers by
    /// writing the ACP block, aborts (1) on an unparseable file, no-ops when
    /// the command already matches. The installer itself is #974's module; here
    /// the loop is what is under test.
    fn fake_zed(path: String) -> EditorSpec<'static> {
        let install_path = path.clone();
        settings_editor_spec(
            "zed",
            SettingsEditorHooks {
                settings_path: Box::new(move || Ok(path.clone())),
                detection_dir: Box::new(|p| {
                    Path::new(p)
                        .parent()
                        .map(|d| d.to_string_lossy().into_owned())
                        .unwrap_or_default()
                }),
                current_command: Box::new(|p| Ok(read_agent_server_command(p))),
                install: Box::new(move |binary_path, _out, _err| {
                    if let Ok(existing) = fs::read_to_string(&install_path) {
                        let (_, body) = split_bom(&existing);
                        if strip_jsonc(body)
                            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
                            .is_none()
                        {
                            return Ok(1);
                        }
                    }
                    let body = format!(
                        "{{\"agent_servers\":{{\"Phantombot\":{{\"command\":\"{binary_path}\",\"args\":[\"acp\"],\"env\":{{}}}}}}}}"
                    );
                    fs::write(&install_path, body).map_err(|e| e.to_string())?;
                    Ok(0)
                }),
            },
        )
    }

    fn workdir_with_zed() -> (TempDir, String) {
        let dir = TempDir::new().unwrap();
        let zed_dir = dir.path().join("zed");
        fs::create_dir_all(&zed_dir).unwrap();
        let settings = zed_dir.join("settings.json");
        (dir, settings.to_string_lossy().into_owned())
    }

    // ── known_editors ──────────────────────────────────────────────────────

    #[test]
    fn known_editors_are_wired_to_the_real_installer_modules() {
        let editors = known_editors();
        let ids: Vec<&str> = editors.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["zed", "jetbrains", "vscode", "opencode"]);
        // Settings-model editors carry all four hooks; self-driven editors
        // reconcile.
        for e in &editors[..2] {
            assert!(e.settings_path.is_some());
            assert!(e.detection_dir.is_some());
            assert!(e.current_command.is_some());
            assert!(e.install.is_some());
            assert!(e.reconcile.is_none());
        }
        for e in &editors[2..] {
            assert!(e.reconcile.is_some());
            assert!(e.settings_path.is_none());
        }
    }

    #[test]
    fn editor_detection_dirs_match_the_typescript_dirname() {
        assert_eq!(
            path_dirname("/home/u/.config/zed/settings.json"),
            "/home/u/.config/zed"
        );
        assert_eq!(path_dirname("settings.json"), ".");
        assert_eq!(path_dirname("/settings.json"), "/");
        assert_eq!(
            path_dirname("C:\\Users\\u\\.jetbrains\\acp.json"),
            "C:\\Users\\u\\.jetbrains"
        );
    }

    // ── reconcile loop, settings-model editor ─────────────────────────────

    #[test]
    fn editor_not_installed_is_not_detected_and_creates_nothing() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("no-such-editor").join("settings.json");
        let results = reconcile_editor_connectors(
            BIN,
            true,
            &[fake_zed(missing.to_string_lossy().into_owned())],
            None,
            None,
        );
        assert_eq!(results[0].action, EditorConnectorAction::NotDetected);
        assert!(!missing.parent().unwrap().exists());
    }

    #[test]
    fn registers_when_missing_then_is_idempotent() {
        let (_dir, settings) = workdir_with_zed();
        let first =
            reconcile_editor_connectors(BIN, true, &[fake_zed(settings.clone())], None, None);
        assert_eq!(first[0].action, EditorConnectorAction::Registered);
        assert_eq!(read_agent_server_command(&settings).as_deref(), Some(BIN));

        let before = fs::read_to_string(&settings).unwrap();
        let second =
            reconcile_editor_connectors(BIN, true, &[fake_zed(settings.clone())], None, None);
        assert_eq!(second[0].action, EditorConnectorAction::Current);
        assert_eq!(fs::read_to_string(&settings).unwrap(), before);
    }

    #[test]
    fn updates_when_the_registered_binary_path_differs() {
        let (_dir, settings) = workdir_with_zed();
        fs::write(
            &settings,
            "{\"agent_servers\":{\"Phantombot\":{\"command\":\"/old/path\",\"args\":[\"acp\"],\"env\":{}}}}",
        )
        .unwrap();
        let results =
            reconcile_editor_connectors(BIN, true, &[fake_zed(settings.clone())], None, None);
        assert_eq!(results[0].action, EditorConnectorAction::Updated);
        assert_eq!(read_agent_server_command(&settings).as_deref(), Some(BIN));
    }

    #[test]
    fn report_only_reports_stale_and_writes_nothing() {
        let (_dir, settings) = workdir_with_zed();
        let results =
            reconcile_editor_connectors(BIN, false, &[fake_zed(settings.clone())], None, None);
        assert_eq!(results[0].action, EditorConnectorAction::Stale);
        assert!(!Path::new(&settings).exists());
    }

    #[test]
    fn unparseable_settings_aborts_with_error_and_file_untouched() {
        let (_dir, settings) = workdir_with_zed();
        let broken = "{ \"theme\": \"One Dark";
        fs::write(&settings, broken).unwrap();
        let results =
            reconcile_editor_connectors(BIN, true, &[fake_zed(settings.clone())], None, None);
        assert_eq!(results[0].action, EditorConnectorAction::Error);
        assert_eq!(
            results[0].error.as_deref(),
            Some("settings file not parseable as JSONC — left untouched")
        );
        assert_eq!(fs::read_to_string(&settings).unwrap(), broken);
    }

    #[test]
    fn per_editor_isolation_one_failing_editor_does_not_sink_the_others() {
        let (_dir, settings) = workdir_with_zed();
        let mut exploding = EditorSpec::new("boom");
        exploding.settings_path = Some(Box::new(|| Err("kaboom".to_string())));
        exploding.detection_dir = Some(Box::new(|p| p.to_string()));
        exploding.current_command = Some(Box::new(|_| Ok(None)));
        exploding.install = Some(Box::new(|_, _, _| Ok(0)));

        let results =
            reconcile_editor_connectors(BIN, true, &[exploding, fake_zed(settings)], None, None);
        assert_eq!(results[0].action, EditorConnectorAction::Error);
        assert!(results[0].error.as_deref().unwrap().contains("kaboom"));
        assert_eq!(results[1].action, EditorConnectorAction::Registered);
    }

    #[test]
    fn incomplete_settings_editor_is_an_error_not_a_panic() {
        let results =
            reconcile_editor_connectors(BIN, true, &[EditorSpec::new("halfbaked")], None, None);
        assert_eq!(results[0].action, EditorConnectorAction::Error);
        assert!(results[0]
            .error
            .as_deref()
            .unwrap()
            .contains("neither reconcile-driven"));
    }

    #[test]
    fn installer_chatter_goes_to_the_supplied_sinks_and_is_dropped_by_default() {
        let (_dir, settings) = workdir_with_zed();
        let installed_with_sinks = settings.clone();
        let spec = settings_editor_spec(
            "zed",
            SettingsEditorHooks {
                settings_path: Box::new(move || Ok(installed_with_sinks.clone())),
                detection_dir: Box::new(|p| {
                    Path::new(p)
                        .parent()
                        .map(|d| d.to_string_lossy().into_owned())
                        .unwrap_or_default()
                }),
                current_command: Box::new(|p| Ok(read_agent_server_command(p))),
                install: Box::new(move |binary_path, out, err| {
                    out.write("installing");
                    err.write("warning");
                    let body = format!(
                        "{{\"agent_servers\":{{\"Phantombot\":{{\"command\":\"{binary_path}\"}}}}}}"
                    );
                    fs::write(&settings, body).map_err(|e| e.to_string())?;
                    Ok(0)
                }),
            },
        );
        struct Buf(String);
        impl WriteSink for Buf {
            fn write(&mut self, text: &str) {
                self.0.push_str(text);
            }
        }
        let mut captured_out = Buf(String::new());
        let mut captured_err = Buf(String::new());
        let r = reconcile_editor_connectors(
            BIN,
            true,
            &[spec],
            Some(&mut captured_out),
            Some(&mut captured_err),
        );
        assert_eq!(r[0].action, EditorConnectorAction::Registered);
        assert_eq!(captured_out.0, "installing");
        assert_eq!(captured_err.0, "warning");

        // No sinks: installer chatter is dropped, registration still lands.
        let (_dir2, settings2) = workdir_with_zed();
        let r = reconcile_editor_connectors(
            "other-bin",
            true,
            &[fake_zed(settings2.clone())],
            None,
            None,
        );
        assert_eq!(r[0].action, EditorConnectorAction::Registered);
        assert_eq!(
            read_agent_server_command(&settings2).as_deref(),
            Some("other-bin")
        );
    }

    // ── read_agent_server_command ─────────────────────────────────────────

    #[test]
    fn read_agent_server_command_reads_a_bom_prefixed_file() {
        let (_dir, settings) = workdir_with_zed();
        fs::write(
            &settings,
            "\u{FEFF}{ \"agent_servers\": { \"Phantombot\": { \"command\": \"/opt/pb\" } } }",
        )
        .unwrap();
        assert_eq!(
            read_agent_server_command(&settings).as_deref(),
            Some("/opt/pb")
        );
    }

    #[test]
    fn read_agent_server_command_tolerates_comments_and_trailing_commas() {
        let (_dir, settings) = workdir_with_zed();
        fs::write(
            &settings,
            r#"{
                // zed theme
                "theme": "One Dark",
                /* agent block */
                "agent_servers": {
                    "Phantombot": { "command": "/usr/local/bin/pb", },
                },
            }"#,
        )
        .unwrap();
        assert_eq!(
            read_agent_server_command(&settings).as_deref(),
            Some("/usr/local/bin/pb")
        );
    }

    #[test]
    fn read_agent_server_command_ignores_comment_markers_inside_strings() {
        let (_dir, settings) = workdir_with_zed();
        fs::write(
            &settings,
            r#"{"note":"http://example.com /* not a comment */","agent_servers":{"Phantombot":{"command":"/opt/pb"}}}"#,
        )
        .unwrap();
        assert_eq!(
            read_agent_server_command(&settings).as_deref(),
            Some("/opt/pb")
        );
    }

    #[test]
    fn read_agent_server_command_returns_none_for_missing_or_malformed_files() {
        let (_dir, settings) = workdir_with_zed();
        assert_eq!(read_agent_server_command("/no/such/file.json"), None);
        fs::write(&settings, "{ \"theme\": \"One Dark").unwrap();
        assert_eq!(read_agent_server_command(&settings), None);
        fs::write(
            &settings,
            "{\"agent_servers\":{\"Phantombot\":{\"command\":42}}}",
        )
        .unwrap();
        assert_eq!(read_agent_server_command(&settings), None);
    }

    // ── vscodeResultToConnector mapping ───────────────────────────────────

    #[test]
    fn repair_mode_maps_installed_to_registered_and_updated_to_updated() {
        let installed = vscode_result(VscodeInstallAction::Installed, Some("code"), "x");
        assert_eq!(
            vscode_result_to_connector(&installed, true).action,
            EditorConnectorAction::Registered
        );
        let updated = vscode_result(VscodeInstallAction::Updated, Some("code"), "x");
        assert_eq!(
            vscode_result_to_connector(&updated, true).action,
            EditorConnectorAction::Updated
        );
    }

    #[test]
    fn report_only_maps_would_install_and_would_update_to_stale() {
        for action in [VscodeInstallAction::Installed, VscodeInstallAction::Updated] {
            let r = vscode_result(action, Some("code"), "x");
            assert_eq!(
                vscode_result_to_connector(&r, false).action,
                EditorConnectorAction::Stale
            );
        }
    }

    #[test]
    fn reinstalled_maps_to_updated_in_repair_and_stale_in_report_only() {
        let r = vscode_result(VscodeInstallAction::Reinstalled, Some("code"), "x");
        assert_eq!(
            vscode_result_to_connector(&r, true).action,
            EditorConnectorAction::Updated
        );
        assert_eq!(
            vscode_result_to_connector(&r, false).action,
            EditorConnectorAction::Stale
        );
    }

    #[test]
    fn not_detected_and_current_pass_through_with_code_cli_as_settings_path() {
        let nd = vscode_result(VscodeInstallAction::NotDetected, None, "x");
        let r = vscode_result_to_connector(&nd, true);
        assert_eq!(r.action, EditorConnectorAction::NotDetected);
        assert_eq!(r.settings_path, "");
        let cur = vscode_result(VscodeInstallAction::Current, Some("/usr/bin/code"), "x");
        let r = vscode_result_to_connector(&cur, true);
        assert_eq!(r.action, EditorConnectorAction::Current);
        assert_eq!(r.settings_path, "/usr/bin/code");
    }

    #[test]
    fn error_carries_the_message() {
        let mut r = vscode_result(VscodeInstallAction::Error, None, "install-extension failed");
        r.code = 1;
        let c = vscode_result_to_connector(&r, true);
        assert_eq!(c.action, EditorConnectorAction::Error);
        assert!(c
            .error
            .as_deref()
            .unwrap()
            .contains("install-extension failed"));
    }

    // ── opencodeResultToConnector mapping ─────────────────────────────────

    #[test]
    fn opencode_mapping_covers_every_action() {
        let nd = opencode_result(OpencodeInstallAction::NotDetected, "", "x");
        let r = opencode_result_to_connector(&nd, true);
        assert_eq!(r.action, EditorConnectorAction::NotDetected);
        assert_eq!(r.settings_path, "");

        let cur = opencode_result(
            OpencodeInstallAction::Current,
            "/home/u/.config/opencode/opencode.json",
            "x",
        );
        let r = opencode_result_to_connector(&cur, true);
        assert_eq!(r.action, EditorConnectorAction::Current);
        assert_eq!(r.settings_path, "/home/u/.config/opencode/opencode.json");

        let reg = opencode_result(OpencodeInstallAction::Registered, "/cfg", "x");
        assert_eq!(
            opencode_result_to_connector(&reg, true).action,
            EditorConnectorAction::Registered
        );
        assert_eq!(
            opencode_result_to_connector(&reg, false).action,
            EditorConnectorAction::Stale
        );

        let upd = opencode_result(OpencodeInstallAction::Updated, "/cfg", "x");
        assert_eq!(
            opencode_result_to_connector(&upd, true).action,
            EditorConnectorAction::Updated
        );
        assert_eq!(
            opencode_result_to_connector(&upd, false).action,
            EditorConnectorAction::Stale
        );

        let err = opencode_result(OpencodeInstallAction::Error, "/cfg", "bad json");
        let r = opencode_result_to_connector(&err, true);
        assert_eq!(r.action, EditorConnectorAction::Error);
        assert!(r.error.as_deref().unwrap().contains("bad json"));
    }

    // ── reconcileVscode proposed-api allow-list gating ────────────────────

    fn hooks_with(
        calls: Rc<RefCell<Vec<&'static str>>>,
        install: Option<VscodeInstallResult>,
        check: Option<VscodeInstallResult>,
        ensure: Option<ProposedApiResult>,
        check_argv: Option<ProposedApiResult>,
    ) -> VscodeReconcileHooks<'static> {
        let install_override = install;
        let check_override = check;
        let ensure_override = ensure;
        let check_argv_override = check_argv;
        let c1 = calls.clone();
        VscodeReconcileHooks {
            install: Box::new(move || match &install_override {
                Some(r) => r.clone(),
                None => {
                    c1.borrow_mut().push("install");
                    vscode_result(VscodeInstallAction::Installed, None, "x")
                }
            }),
            check: Box::new({
                let c2 = calls.clone();
                move || match &check_override {
                    Some(r) => r.clone(),
                    None => {
                        c2.borrow_mut().push("check");
                        vscode_result(VscodeInstallAction::Current, None, "x")
                    }
                }
            }),
            ensure_argv: Box::new({
                let c3 = calls.clone();
                move |_| match &ensure_override {
                    Some(r) => r.clone(),
                    None => {
                        c3.borrow_mut().push("ensureArgv");
                        ProposedApiResult {
                            status: ProposedApiStatus::Enabled,
                            argv_path: "/fake/argv.json".to_string(),
                            error: None,
                        }
                    }
                }
            }),
            check_argv: Box::new(move |_| match &check_argv_override {
                Some(r) => r.clone(),
                None => {
                    calls.borrow_mut().push("checkArgv");
                    ProposedApiResult {
                        status: ProposedApiStatus::Stale,
                        argv_path: "/fake/argv.json".to_string(),
                        error: None,
                    }
                }
            }),
        }
    }

    fn empty_calls() -> Rc<RefCell<Vec<&'static str>>> {
        Rc::new(RefCell::new(Vec::new()))
    }

    #[test]
    fn vscode_absent_never_reads_or_writes_argv() {
        let calls = empty_calls();
        let h = hooks_with(
            calls.clone(),
            Some(vscode_result(VscodeInstallAction::NotDetected, None, "x")),
            None,
            None,
            None,
        );
        let r = reconcile_vscode(true, &h);
        assert_eq!(r.action, EditorConnectorAction::NotDetected);
        assert_eq!(r.proposed_api, None);
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn failed_extension_install_leaves_argv_alone() {
        let calls = empty_calls();
        let mut failed = vscode_result(VscodeInstallAction::Error, None, "boom");
        failed.code = 1;
        let h = hooks_with(calls.clone(), Some(failed), None, None, None);
        let r = reconcile_vscode(true, &h);
        assert_eq!(r.action, EditorConnectorAction::Error);
        assert_eq!(r.proposed_api, None);
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn repair_mode_writes_the_allow_list_after_installing() {
        let calls = empty_calls();
        let h = hooks_with(calls.clone(), None, None, None, None);
        let r = reconcile_vscode(true, &h);
        assert_eq!(r.action, EditorConnectorAction::Registered);
        assert_eq!(r.proposed_api, Some(ProposedApiStatus::Enabled));
        assert_eq!(*calls.borrow(), vec!["install", "ensureArgv"]);
    }

    #[test]
    fn report_only_mode_checks_but_never_writes_the_allow_list() {
        let calls = empty_calls();
        let h = hooks_with(calls.clone(), None, None, None, None);
        let r = reconcile_vscode(false, &h);
        assert_eq!(r.proposed_api, Some(ProposedApiStatus::Stale));
        assert_eq!(*calls.borrow(), vec!["check", "checkArgv"]);
    }

    #[test]
    fn installed_but_not_allow_listed_reads_as_broken() {
        let calls = empty_calls();
        let h = hooks_with(calls.clone(), None, None, None, None);
        let r = reconcile_vscode(false, &h);
        assert_eq!(r.action, EditorConnectorAction::Current);
        assert!(editor_connector_broken(&r));
    }

    #[test]
    fn freshly_enabled_allow_list_is_not_broken() {
        let calls = empty_calls();
        let h = hooks_with(calls, None, None, None, None);
        let r = reconcile_vscode(true, &h);
        assert_eq!(r.proposed_api, Some(ProposedApiStatus::Enabled));
        assert!(!editor_connector_broken(&r));
    }

    #[test]
    fn argv_error_surfaces_as_broken_with_its_detail() {
        let calls = empty_calls();
        let h = hooks_with(
            calls,
            None,
            None,
            Some(ProposedApiResult {
                status: ProposedApiStatus::Error,
                argv_path: "/fake/argv.json".to_string(),
                error: Some("not parseable as JSONC".to_string()),
            }),
            None,
        );
        let r = reconcile_vscode(true, &h);
        assert_eq!(r.proposed_api, Some(ProposedApiStatus::Error));
        assert!(r
            .proposed_api_error
            .as_deref()
            .unwrap()
            .contains("not parseable"));
        assert!(editor_connector_broken(&r));
    }

    #[test]
    fn an_allow_listed_current_extension_is_healthy_and_quiet() {
        let calls = empty_calls();
        let h = hooks_with(
            calls,
            None,
            None,
            None,
            Some(ProposedApiResult {
                status: ProposedApiStatus::Current,
                argv_path: "/fake/argv.json".to_string(),
                error: None,
            }),
        );
        let r = reconcile_vscode(false, &h);
        assert_eq!(r.action, EditorConnectorAction::Current);
        assert_eq!(r.proposed_api, Some(ProposedApiStatus::Current));
        assert!(!editor_connector_broken(&r));
    }

    #[test]
    fn resolved_code_cli_is_threaded_into_the_repair_argv_step() {
        let cli = "C:\\Program Files\\Microsoft VS Code\\bin\\code.cmd";
        let seen: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let seen_c = seen.clone();
        let calls = empty_calls();
        let h = VscodeReconcileHooks {
            install: Box::new(move || {
                vscode_result(VscodeInstallAction::Installed, Some(cli), "x")
            }),
            check: Box::new(|| vscode_result(VscodeInstallAction::Current, None, "x")),
            ensure_argv: Box::new(move |code| {
                *seen_c.borrow_mut() = code.map(str::to_string);
                ProposedApiResult {
                    status: ProposedApiStatus::Enabled,
                    argv_path: "/fake/argv.json".to_string(),
                    error: None,
                }
            }),
            check_argv: Box::new(|_| ProposedApiResult {
                status: ProposedApiStatus::Current,
                argv_path: "/fake/argv.json".to_string(),
                error: None,
            }),
        };
        let _ = calls;
        let r = reconcile_vscode(true, &h);
        assert_eq!(seen.borrow().as_deref(), Some(cli));
        assert_eq!(r.proposed_api, Some(ProposedApiStatus::Enabled));
    }

    #[test]
    fn resolved_code_cli_is_threaded_into_the_report_only_argv_step() {
        let seen: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let seen_c = seen.clone();
        let h = VscodeReconcileHooks {
            install: Box::new(|| vscode_result(VscodeInstallAction::Installed, None, "x")),
            check: Box::new(|| {
                vscode_result(VscodeInstallAction::Current, Some("code-insiders"), "x")
            }),
            ensure_argv: Box::new(|_| ProposedApiResult {
                status: ProposedApiStatus::Enabled,
                argv_path: "/fake/argv.json".to_string(),
                error: None,
            }),
            check_argv: Box::new(move |code| {
                *seen_c.borrow_mut() = code.map(str::to_string);
                ProposedApiResult {
                    status: ProposedApiStatus::Current,
                    argv_path: "/fake/argv.json".to_string(),
                    error: None,
                }
            }),
        };
        reconcile_vscode(false, &h);
        assert_eq!(seen.borrow().as_deref(), Some("code-insiders"));
    }

    #[test]
    fn no_resolved_cli_means_no_override_for_the_argv_step() {
        let seen: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let seen_c = seen.clone();
        let h = VscodeReconcileHooks {
            install: Box::new(|| vscode_result(VscodeInstallAction::Installed, None, "x")),
            check: Box::new(|| vscode_result(VscodeInstallAction::Current, None, "x")),
            ensure_argv: Box::new(move |code| {
                *seen_c.borrow_mut() = code.map(str::to_string);
                ProposedApiResult {
                    status: ProposedApiStatus::Enabled,
                    argv_path: "/fake/argv.json".to_string(),
                    error: None,
                }
            }),
            check_argv: Box::new(|_| ProposedApiResult {
                status: ProposedApiStatus::Current,
                argv_path: "/fake/argv.json".to_string(),
                error: None,
            }),
        };
        reconcile_vscode(true, &h);
        assert_eq!(*seen.borrow(), None);
    }

    // ── reconcile loop with self-driven editors ───────────────────────────

    #[test]
    fn self_driven_editor_receives_the_repair_flag() {
        let saw: Rc<Cell<Option<bool>>> = Rc::new(Cell::new(None));
        let saw_c = saw.clone();
        let mut spec = EditorSpec::new("vscode");
        spec.reconcile = Some(Box::new(move |ctx| {
            saw_c.set(Some(ctx.repair));
            Ok(EditorConnectorResult::simple(
                "vscode",
                EditorConnectorAction::Registered,
                "code",
            ))
        }));
        let r = reconcile_editor_connectors(BIN, true, &[spec], None, None);
        assert_eq!(saw.get(), Some(true));
        assert_eq!(r[0].action, EditorConnectorAction::Registered);
    }

    #[test]
    fn self_driven_editor_receives_repair_false_in_report_only() {
        let saw: Rc<Cell<Option<bool>>> = Rc::new(Cell::new(None));
        let saw_c = saw.clone();
        let mut spec = EditorSpec::new("vscode");
        spec.reconcile = Some(Box::new(move |ctx| {
            saw_c.set(Some(ctx.repair));
            Ok(EditorConnectorResult::simple(
                "vscode",
                EditorConnectorAction::Stale,
                "code",
            ))
        }));
        reconcile_editor_connectors(BIN, false, &[spec], None, None);
        assert_eq!(saw.get(), Some(false));
    }

    #[test]
    fn a_failing_reconcile_is_isolated_and_the_next_editor_still_runs() {
        let mut boom = EditorSpec::new("vscode");
        boom.reconcile = Some(Box::new(|_| Err("vscode kaboom".to_string())));
        let mut healthy = EditorSpec::new("vscode");
        healthy.reconcile = Some(Box::new(|_| {
            Ok(EditorConnectorResult::simple(
                "vscode",
                EditorConnectorAction::Current,
                "code",
            ))
        }));
        let r = reconcile_editor_connectors(BIN, true, &[boom, healthy], None, None);
        assert_eq!(r[0].action, EditorConnectorAction::Error);
        assert!(r[0].error.as_deref().unwrap().contains("vscode kaboom"));
        assert_eq!(r[1].action, EditorConnectorAction::Current);
    }

    #[test]
    fn vscode_editor_spec_is_self_driven() {
        let calls = empty_calls();
        let hooks = hooks_with(calls.clone(), None, None, None, None);
        let spec = vscode_editor_spec(hooks);
        assert_eq!(spec.id, "vscode");
        assert!(spec.reconcile.is_some());
        let r = reconcile_editor_connectors(BIN, true, &[spec], None, None);
        assert_eq!(r[0].action, EditorConnectorAction::Registered);
        assert_eq!(*calls.borrow(), vec!["install", "ensureArgv"]);
    }

    #[test]
    fn opencode_editor_spec_maps_its_installer_result() {
        let spec = opencode_editor_spec(Box::new(|_binary, _repair| {
            opencode_result(
                OpencodeInstallAction::Registered,
                "/cfg/opencode.json",
                "ok",
            )
        }));
        assert_eq!(spec.id, "opencode");
        let r = reconcile_editor_connectors(BIN, true, &[spec], None, None);
        assert_eq!(r[0].action, EditorConnectorAction::Registered);
        assert_eq!(r[0].settings_path, "/cfg/opencode.json");
    }

    // ── editorConnectorBroken ─────────────────────────────────────────────

    #[test]
    fn broken_covers_error_and_stale_states_but_not_a_clean_current() {
        let mut clean = EditorConnectorResult::simple("zed", EditorConnectorAction::Current, "/p");
        assert!(!editor_connector_broken(&clean));
        clean.proposed_api = Some(ProposedApiStatus::Current);
        assert!(!editor_connector_broken(&clean));

        for action in [EditorConnectorAction::Error, EditorConnectorAction::Stale] {
            let r = EditorConnectorResult::simple("zed", action, "/p");
            assert!(editor_connector_broken(&r));
        }
        let mut r = EditorConnectorResult::simple("vscode", EditorConnectorAction::Current, "code");
        for status in [ProposedApiStatus::Error, ProposedApiStatus::Stale] {
            r.proposed_api = Some(status);
            assert!(editor_connector_broken(&r));
        }
        r.proposed_api = Some(ProposedApiStatus::Enabled);
        assert!(!editor_connector_broken(&r));
    }

    #[test]
    fn action_vocabulary_strings_match_the_ts() {
        assert_eq!(EditorConnectorAction::NotDetected.as_str(), "not-detected");
        assert_eq!(EditorConnectorAction::Current.as_str(), "current");
        assert_eq!(EditorConnectorAction::Registered.as_str(), "registered");
        assert_eq!(EditorConnectorAction::Updated.as_str(), "updated");
        assert_eq!(EditorConnectorAction::Stale.as_str(), "stale");
        assert_eq!(EditorConnectorAction::Error.as_str(), "error");
        assert_eq!(ProposedApiStatus::Enabled.as_str(), "enabled");
        assert_eq!(ProposedApiStatus::Stale.as_str(), "stale");
    }
}
