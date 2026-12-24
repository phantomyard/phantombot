//! The tools a native turn offers its model, and running the calls it makes.
//!
//! Three surfaces, as with pi: none (the threat judge), the two session tools
//! of a sandboxed turn, or the full set.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rig_core::completion::ToolDefinition;
use rig_core::message::ToolName;
use serde_json::{json, Value};

use super::files::{self, Dirs, ToolOutput};
use super::shell::{self, ShellContext};
use crate::mcp_catalog::{CatalogContent, CatalogResult, ToolCatalog};
use crate::pbot_tools::PbotContext;
use crate::sandbox::mcp_server::{
    invoke_session, security_mcp_tools, session_from_env, session_tool_body, session_tool_result,
};
use crate::sandbox::session::{SessionDescriptor, ENV_SECURITY_SESSION};
use crate::turn::body_guard::body_path_guard_check;
use crate::turn::harness::AbortSignal;

const OUTSIDE_SANDBOX: &str = "This tool is outside the sandbox and grants. Request an \
owner-authorized permission expansion; do not route around it.";

/// What one call gave back, for the model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallOutput {
    pub text: String,
    /// `(base64, mime type)`.
    pub images: Vec<(String, String)>,
    pub is_error: bool,
}

impl CallOutput {
    pub fn error(text: impl Into<String>) -> Self {
        CallOutput {
            text: text.into(),
            images: Vec::new(),
            is_error: true,
        }
    }
}

impl From<Result<ToolOutput, String>> for CallOutput {
    fn from(result: Result<ToolOutput, String>) -> Self {
        match result {
            Err(e) => CallOutput::error(e),
            Ok(out) => CallOutput {
                text: out.text,
                images: out
                    .image
                    .map(|i| (i.data, i.mime.to_string()))
                    .into_iter()
                    .collect(),
                is_error: false,
            },
        }
    }
}

/// One call, as the model made it.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub args: Value,
}

/// Answers a question about an image file with a model that can see.
pub type LookAtImage = Box<dyn Fn(&str, &str) -> CallOutput + Send + Sync>;

enum Surface {
    None,
    /// `None` when the descriptor is malformed: every tool is then refused.
    Session(Option<SessionDescriptor>),
    Full,
}

/// Runs a turn's tools.
pub struct Tools {
    surface: Surface,
    cwd: PathBuf,
    home: Option<PathBuf>,
    env: BTreeMap<String, String>,
    temp_dir: PathBuf,
    abort: AbortSignal,
    catalog: Option<ToolCatalog<PbotContext>>,
    look_at_image: Option<LookAtImage>,
    /// Two calls of one batch may change the same file.
    writing: Mutex<()>,
}

impl Tools {
    pub fn none(abort: AbortSignal) -> Self {
        Tools {
            surface: Surface::None,
            cwd: PathBuf::new(),
            home: None,
            env: BTreeMap::new(),
            temp_dir: PathBuf::new(),
            abort,
            catalog: None,
            look_at_image: None,
            writing: Mutex::new(()),
        }
    }

    /// The surface `env` calls for: the session's two tools whenever a
    /// session is named, even one that does not parse.
    pub fn from_env(env: BTreeMap<String, String>, cwd: &Path, abort: AbortSignal) -> Self {
        let surface = if env.contains_key(ENV_SECURITY_SESSION) {
            Surface::Session(session_from_env(&env))
        } else {
            Surface::Full
        };
        let temp_dir = env
            .get(crate::config::pi_routing::ENV_PHANTOMBOT_TMP_DIR)
            .filter(|d| !d.trim().is_empty())
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let home = env
            .get(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from);
        Tools {
            surface,
            cwd: cwd.to_path_buf(),
            home,
            env,
            temp_dir,
            ..Self::none(abort)
        }
    }

    /// Add the `pbot_*` tools and the persona's MCP servers. A sandboxed turn
    /// never gets them.
    pub fn with_catalog(mut self, catalog: ToolCatalog<PbotContext>) -> Self {
        if matches!(self.surface, Surface::Full) {
            self.catalog = Some(catalog);
        }
        self
    }

    pub fn with_look_at_image(mut self, look: LookAtImage) -> Self {
        if matches!(self.surface, Surface::Full) {
            self.look_at_image = Some(look);
        }
        self
    }

    /// What the next model call may use. `pbot_tools describe` adds to it.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let define = |name: &str, description: &str, schema: Value| {
            ToolName::new(name)
                .ok()
                .map(|name| ToolDefinition::new(name, description, schema))
        };
        let mcp = |tool: &Value| {
            define(
                tool["name"].as_str()?,
                tool["description"].as_str()?,
                tool["inputSchema"].clone(),
            )
        };
        match &self.surface {
            Surface::None | Surface::Session(None) => Vec::new(),
            Surface::Session(Some(_)) => security_mcp_tools()
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(mcp)
                .collect(),
            Surface::Full => {
                let mut out: Vec<ToolDefinition> = built_in()
                    .into_iter()
                    .filter_map(|(name, text, schema)| define(name, text, schema))
                    .collect();
                if self.look_at_image.is_some() {
                    out.extend(define("look_at_image", LOOK_AT_IMAGE, look_schema()));
                }
                for tool in self.catalog.iter().flat_map(ToolCatalog::active_tools) {
                    out.extend(define(
                        &tool.name,
                        &tool.description,
                        Value::Object(tool.input_schema),
                    ));
                }
                out
            }
        }
    }

    /// Run a batch and answer in the order the calls were made. File, shell
    /// and session calls run side by side; catalog calls, which share one
    /// connection hub, run one after the other.
    pub fn run_batch(
        &mut self,
        calls: &[Call],
        on_update: &(dyn Fn(&Call) + Sync),
        on_end: &(dyn Fn(&Call, bool) + Sync),
    ) -> Vec<CallOutput> {
        let mut catalog = self.catalog.take();
        let this = Shared {
            surface: &self.surface,
            cwd: &self.cwd,
            home: self.home.as_deref(),
            env: &self.env,
            temp_dir: &self.temp_dir,
            abort: &self.abort,
            look_at_image: self.look_at_image.as_ref(),
            writing: &self.writing,
        };
        let known = |name: &str| {
            catalog
                .as_ref()
                .is_some_and(|c| c.active_tools().iter().any(|t| t.name == name))
        };
        let from_catalog: Vec<bool> = calls.iter().map(|c| known(&c.name)).collect();
        let outputs = std::thread::scope(|scope| {
            let running: Vec<_> = calls
                .iter()
                .zip(&from_catalog)
                .map(|(call, from_catalog)| {
                    (!from_catalog).then(|| {
                        let this = &this;
                        scope.spawn(move || {
                            let out = this.run(call, &|| on_update(call));
                            on_end(call, out.is_error);
                            out
                        })
                    })
                })
                .collect();
            let shared: Vec<Option<CallOutput>> = calls
                .iter()
                .zip(&from_catalog)
                .map(|(call, from_catalog)| {
                    let catalog = catalog.as_mut().filter(|_| *from_catalog)?;
                    let out = if this.abort.is_aborted() {
                        CallOutput::error("Operation aborted")
                    } else {
                        catalog_output(catalog.call(&call.name, &call.args))
                    };
                    on_end(call, out.is_error);
                    Some(out)
                })
                .collect();
            running
                .into_iter()
                .zip(shared)
                .map(|(thread, shared)| match thread {
                    Some(t) => t
                        .join()
                        .unwrap_or_else(|_| CallOutput::error("The tool failed unexpectedly.")),
                    None => shared.unwrap_or_default(),
                })
                .collect()
        });
        self.catalog = catalog;
        outputs
    }

    pub fn close(&mut self) {
        if let Some(catalog) = &mut self.catalog {
            catalog.close();
        }
    }
}

/// The parts of [`Tools`] a worker thread may hold: all but the catalog.
struct Shared<'a> {
    surface: &'a Surface,
    cwd: &'a Path,
    home: Option<&'a Path>,
    env: &'a BTreeMap<String, String>,
    temp_dir: &'a Path,
    abort: &'a AbortSignal,
    look_at_image: Option<&'a LookAtImage>,
    writing: &'a Mutex<()>,
}

impl Shared<'_> {
    fn run(&self, call: &Call, on_update: &dyn Fn()) -> CallOutput {
        if self.abort.is_aborted() {
            return CallOutput::error("Operation aborted");
        }
        match self.surface {
            Surface::None => not_found(&call.name),
            Surface::Session(session) => match session {
                Some(s) if ["sandbox", "broker"].contains(&call.name.as_str()) => {
                    self.session(s, call)
                }
                _ => CallOutput::error(OUTSIDE_SANDBOX),
            },
            Surface::Full => self
                .built_in(call, on_update)
                .unwrap_or_else(CallOutput::error),
        }
    }

    fn session(&self, session: &SessionDescriptor, call: &Call) -> CallOutput {
        let body = session_tool_body(&call.name, &call.args);
        let reply = match invoke_session(session, &body, Some(self.abort)) {
            Ok(reply) => session_tool_result(&reply),
            Err(e) => return CallOutput::error(e),
        };
        let mut out = CallOutput {
            is_error: reply["isError"] == json!(true),
            ..CallOutput::default()
        };
        for block in reply["content"].as_array().into_iter().flatten() {
            match block["data"].as_str() {
                Some(data) => {
                    let mime = block["mimeType"].as_str().unwrap_or("image/png");
                    out.images.push((data.to_string(), mime.to_string()));
                }
                None => out
                    .text
                    .push_str(block["text"].as_str().unwrap_or_default()),
            }
        }
        out
    }

    /// `Err` is a call whose arguments cannot be read.
    fn built_in(&self, call: &Call, on_update: &dyn Fn()) -> Result<CallOutput, String> {
        let dirs = Dirs {
            cwd: self.cwd,
            home: self.home,
        };
        let text = |key: &str| text_arg(call, key);
        let number = |key: &str| number_arg(call, key);
        let writing = || self.writing.lock().unwrap_or_else(|e| e.into_inner());
        Ok(match call.name.as_str() {
            "read" => files::read(dirs, &text("path")?, number("offset")?, number("limit")?).into(),
            "write" => {
                let (path, content) = (text("path")?, text("content")?);
                let _one = writing();
                files::write(dirs, &path, &content).into()
            }
            "edit" => {
                let path = text("path")?;
                let _one = writing();
                files::edit(dirs, &path, &call.args).into()
            }
            "bash" => {
                let command = text("command")?;
                let timeout = number("timeout")?;
                if let Some(refusal) = body_path_guard_check("bash", Some(&call.args)) {
                    return Err(refusal);
                }
                let ctx = ShellContext {
                    cwd: self.cwd,
                    env: self.env,
                    temp_dir: self.temp_dir,
                    abort: self.abort,
                };
                shell::run(&ctx, &command, timeout, &mut || on_update())
                    .map(ToolOutput::from)
                    .into()
            }
            "look_at_image" => match self.look_at_image {
                Some(look) => look(&text("path")?, &text("question")?),
                None => not_found(&call.name),
            },
            name => not_found(name),
        })
    }
}

fn not_found(name: &str) -> CallOutput {
    CallOutput::error(format!("Tool {name} not found"))
}

fn catalog_output(result: CatalogResult) -> CallOutput {
    let mut out = CallOutput {
        is_error: result.is_error == Some(true),
        ..CallOutput::default()
    };
    let mut texts = Vec::new();
    for block in result.content {
        match block {
            CatalogContent::Text { text } => texts.push(text),
            CatalogContent::Image { data, mime_type } => out.images.push((data, mime_type)),
        }
    }
    out.text = texts.join("\n");
    out
}

fn invalid(call: &Call, key: &str, why: &str) -> String {
    format!(
        "Validation failed for tool \"{}\":\n  - {key}: {why}\n\nReceived arguments:\n{}",
        call.name,
        serde_json::to_string_pretty(&call.args).unwrap_or_default()
    )
}

/// A required string. Models also send bare numbers and booleans.
pub(super) fn text_arg(call: &Call, key: &str) -> Result<String, String> {
    match call.args.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v @ (Value::Number(_) | Value::Bool(_))) => Ok(v.to_string()),
        Some(Value::Null) | None => Err(invalid(call, key, "must have required property")),
        Some(_) => Err(invalid(call, key, "must be string")),
    }
}

/// An optional number, or its text.
pub(super) fn number_arg(call: &Call, key: &str) -> Result<Option<f64>, String> {
    let number = match call.args.get(key) {
        Some(Value::Null) | None => return Ok(None),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) if s.trim().is_empty() => return Ok(None),
        Some(Value::String(s)) => s.trim().parse().ok(),
        Some(_) => None,
    };
    number
        .map(Some)
        .ok_or_else(|| invalid(call, key, "must be number"))
}

const LOOK_AT_IMAGE: &str = "Delegate a vision question to a multimodal image model and get the \
answer. ONLY for models that cannot see images themselves: if YOU already accept image input, do \
NOT use this tool — read the image directly instead, it is faster and cheaper. This exists so a \
text-only model (e.g. a coding model swapped in for a code turn) still has a way to ask about an \
image. Ask a specific question — this is question-driven, not a blind describe.";

fn look_schema() -> Value {
    json!({
        "type": "object",
        "required": ["path", "question"],
        "properties": {
            "path": { "type": "string", "description": "Absolute path to the image file to inspect." },
            "question": {
                "type": "string",
                "description": "The specific question to answer about the image (question-driven, not a one-shot describe)."
            }
        }
    })
}

fn built_in() -> [(&'static str, &'static str, Value); 4] {
    [
        (
            "read",
            "Read the contents of a file. Supports text files and images (jpg, png, gif, webp, bmp). Images are sent as attachments. For text files, output is truncated to 2000 lines or 50KB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.",
            json!({
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Path to the file to read (relative or absolute)" },
                    "offset": { "type": "number", "description": "Line number to start reading from (1-indexed)" },
                    "limit": { "type": "number", "description": "Maximum number of lines to read" }
                }
            }),
        ),
        (
            "bash",
            "Execute a bash command in the current working directory. Returns stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.",
            json!({
                "type": "object",
                "required": ["command"],
                "properties": {
                    "command": { "type": "string", "description": "Shell command to execute" },
                    "timeout": { "type": "number", "description": "Timeout in seconds (optional, no default timeout)" },
                    "description": {
                        "type": "string",
                        "description": "One short plain-English line (about 3-7 words) saying what this command does, e.g. 'Checking PR status' or 'Reading deploy logs'. Shown live to the user. Never put secrets, tokens, URLs or full paths in it."
                    }
                }
            }),
        ),
        (
            "edit",
            "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.",
            json!({
                "type": "object",
                "required": ["path", "edits"],
                "properties": {
                    "path": { "type": "string", "description": "Path to the file to edit (relative or absolute)" },
                    "edits": {
                        "type": "array",
                        "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.",
                        "items": {
                            "type": "object",
                            "required": ["oldText", "newText"],
                            "properties": {
                                "oldText": { "type": "string", "description": "Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call." },
                                "newText": { "type": "string", "description": "Replacement text for this targeted edit." }
                            }
                        }
                    }
                }
            }),
        ),
        (
            "write",
            "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.",
            json!({
                "type": "object",
                "required": ["path", "content"],
                "properties": {
                    "path": { "type": "string", "description": "Path to the file to write (relative or absolute)" },
                    "content": { "type": "string", "description": "Content to write to the file" }
                }
            }),
        ),
    ]
}
