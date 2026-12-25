//! The Configure screen's MCP data path (`src/tui/mcpFlow.ts`), R8.
//!
//! Three calls, deliberately split — they have different failure modes, and
//! the screen has to stay usable when probing is the thing that is broken
//! (the server you cannot reach is usually the one you opened the screen to
//! delete):
//!
//!   - [`list_mcp_servers`] reads the persona's registry ONLY: no network, no
//!     spawned server, so the screen paints the full list instantly and a hung
//!     server cannot stop the user seeing (or deleting) it.
//!   - [`probe_mcp_server_with`] connects to ONE server and counts its tools,
//!     behind the [`McpProber`] seam — the live connection is the MCP hub's.
//!   - [`delete_mcp_server`] removes a registry entry and, when asked, the
//!     vault keys it referenced, behind the [`McpVault`] seam.
//!
//! Neither reimplements the registry: it uses the same `mcp_registry`
//! readers/writers `phantombot mcp` uses, so the CLI and the TUI cannot
//! disagree about what is registered.
//!
//! Two known differences live in that shared registry reader, not here: an
//! `env` auth entry's `secrets` come back in sorted env-var order (Rust holds
//! the map in a `BTreeMap`) where TS's `Object.values` keeps declaration
//! order, and a malformed `mcp.json` error carries serde's wording after the
//! TS prefix.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::mcp::{McpProbeStatus, McpServerRow};
use crate::mcp_hub::McpHub;
use crate::mcp_registry::{
    load_registry, referenced_vault_keys, remove_server, save_registry, McpAuth, McpRegistry,
    McpServerEntry, McpTransport, SecretLookup,
};
use crate::mcp_transport::{LiveMcpConnector, LiveMcpTransportHost, REQUEST_TIMED_OUT};

/// How long one server gets to answer `tools/list` before we call it
/// unreachable.
pub const PROBE_DEADLINE_MS: u64 = 10_000;

/// The auth type a row shows: `McpAuth`'s variant name, `none` when the entry
/// has no auth block.
fn auth_name(auth: &McpAuth) -> &'static str {
    match auth {
        McpAuth::None => "none",
        McpAuth::Env(_) => "env",
        McpAuth::Header { .. } => "header",
        McpAuth::OAuth { .. } => "oauth",
    }
}

fn transport_name(transport: McpTransport) -> &'static str {
    match transport {
        McpTransport::Stdio => "stdio",
        McpTransport::Http => "http",
    }
}

/// `targetOf`: where the row says the server lives — the command line for a
/// stdio server, the endpoint URL for an http one.
pub fn target_of(entry: &McpServerEntry) -> String {
    match entry.transport {
        McpTransport::Stdio => {
            // `${command ?? ""} ${args.join(" ")}`.trim() — JS trim.
            let line = format!(
                "{} {}",
                entry.command.as_deref().unwrap_or(""),
                entry
                    .args
                    .as_ref()
                    .map(|args| args.join(" "))
                    .unwrap_or_default()
            );
            crate::js::trim(&line).to_string()
        }
        McpTransport::Http => entry.url.clone().unwrap_or_default(),
    }
}

/// The row mapping over a loaded registry. Server ids are lowercase ASCII
/// (the registry's grammar), so the map's key order is ECMAScript `.sort()`'s.
pub fn rows_from_registry(registry: &McpRegistry) -> Vec<McpServerRow> {
    registry
        .mcp_servers
        .iter()
        .map(|(name, entry)| McpServerRow {
            name: name.clone(),
            transport: transport_name(entry.transport).to_string(),
            auth: Some(auth_name(&entry.auth).to_string()),
            target: Some(target_of(entry)),
            tools: None,
            status: McpProbeStatus::Unknown,
            detail: None,
            secrets: referenced_vault_keys(entry),
        })
        .collect()
}

/// `listMcpServers`: the registered servers, straight off disk, in the CLI's
/// sort order, every row `unknown` — nothing is probed here; the screen asks
/// for probes itself.
pub fn list_mcp_servers(persona_dir: &Path) -> Result<Vec<McpServerRow>, String> {
    let registry = load_registry(persona_dir)?;
    Ok(rows_from_registry(&registry))
}

/// What a probe found (`probeMcpServer`'s result).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub ok: bool,
    pub tools: Option<u32>,
    pub detail: String,
}

/// The timeout wording the hub raises: `no answer in ${Math.round(ms/1000)}s`.
pub fn no_answer_detail(deadline_ms: u64) -> String {
    format!("no answer in {}s", (deadline_ms as f64 / 1000.0).round())
}

/// The probe seam: connect to one registered server and count the tools
/// `tools/list` answers.
///
/// The tool COUNT is the proof of life, as `mcp status` uses it: a server
/// that accepts a connection but answers nothing to `tools/list` is not
/// usable. Implementations return the client's own error string ("401
/// Unauthorized", "command not found: uvx"), never a wrapper sentence — a
/// wrapper would bury what the operator needs.
pub trait McpProber {
    fn count_tools(
        &mut self,
        registry: &McpRegistry,
        name: &str,
        deadline_ms: u64,
    ) -> Result<usize, String>;
}

/// `probeMcpServer`. A name that is not registered is answered without
/// touching the hub; a registry that will not load is the `Err` (TS rejects
/// the promise).
///
/// A fresh hub and vault per probe, closed before returning, is the
/// implementation's job: holding one open for the screen's lifetime would
/// leave a spawned stdio child running after the user navigated away.
pub fn probe_mcp_server_with(
    prober: &mut dyn McpProber,
    persona_dir: &Path,
    name: &str,
    deadline_ms: u64,
) -> Result<ProbeResult, String> {
    let registry = load_registry(persona_dir)?;
    if !registry.mcp_servers.contains_key(name) {
        return Ok(ProbeResult {
            ok: false,
            tools: None,
            detail: "not registered".to_string(),
        });
    }
    match prober.count_tools(&registry, name, deadline_ms) {
        Ok(n) => Ok(ProbeResult {
            ok: true,
            tools: Some(u32::try_from(n).unwrap_or(u32::MAX)),
            detail: format!("{n} tool(s)"),
        }),
        Err(message) => Ok(ProbeResult {
            ok: false,
            tools: None,
            detail: message,
        }),
    }
}

/// The live prober: a fresh hub over the persona's registry and its EXISTING
/// vault, closed before returning (`finally { await hub.close(); vault.close() }`
/// in `mcpFlow.ts`).
///
/// A fresh hub per probe, never one held for the screen's lifetime: a stdio
/// child would outlive the navigation away. The vault is opened, never
/// created (`resolve::open`): a probe must not write an `identity.json` the
/// persona never had. A persona without a vault resolves no secrets, which is
/// the same miss an absent key gives — a stdio server without auth still
/// probes.
pub struct LiveMcpProber {
    persona_dir: PathBuf,
}

impl LiveMcpProber {
    pub fn new(persona_dir: &Path) -> Self {
        LiveMcpProber {
            persona_dir: persona_dir.to_path_buf(),
        }
    }
}

/// The vault a probe resolves its secrets from: the persona's existing vault,
/// or an empty one (`openPersonaVault` in TS would create an identity here;
/// the Rust engine never writes one for a probe).
enum ProbeVault {
    Vault(Rc<crate::vault::store::Vault>),
    Empty,
}

impl SecretLookup for ProbeVault {
    fn get(&self, name: &str) -> Option<String> {
        match self {
            ProbeVault::Vault(vault) => vault.get(name),
            ProbeVault::Empty => None,
        }
    }
}

impl McpProber for LiveMcpProber {
    fn count_tools(
        &mut self,
        registry: &McpRegistry,
        name: &str,
        deadline_ms: u64,
    ) -> Result<usize, String> {
        let (mut host, vault) = match crate::vault::resolve::open(&self.persona_dir) {
            Some(vault) => {
                let vault = Rc::new(vault);
                (
                    LiveMcpTransportHost::with_vault(Rc::clone(&vault)),
                    ProbeVault::Vault(vault),
                )
            }
            None => (LiveMcpTransportHost::new(), ProbeVault::Empty),
        };
        // `Promise.race([hub.tools(name), timeout(deadline)])`: ONE deadline for
        // the whole probe. The transport gets only the time left for each
        // wait, so a server that keeps chatting or answers slowly on each
        // request cannot stretch the call past it.
        let deadline = Instant::now() + Duration::from_millis(deadline_ms);
        host.request_timeout_ms = Some(deadline_ms);
        host.deadline = Some(deadline);
        let mut hub = McpHub::new(
            registry.clone(),
            Box::new(LiveMcpConnector::new(host, vault)),
        );
        let result = match hub.tools(name) {
            Ok(tools) => Ok(tools.len()),
            // A wait that ran out of the deadline reports the screen's own
            // wording, on either transport (`no answer in ${n}s`).
            Err(message) if message == REQUEST_TIMED_OUT => Err(no_answer_detail(deadline_ms)),
            Err(message) => Err(message),
        };
        hub.close();
        result
    }
}

/// [`probe_mcp_server_with`] with the live hub behind it.
pub fn probe_mcp_server_live(
    persona_dir: &Path,
    name: &str,
    deadline_ms: u64,
) -> Result<ProbeResult, String> {
    let mut prober = LiveMcpProber::new(persona_dir);
    probe_mcp_server_with(&mut prober, persona_dir, name, deadline_ms)
}

/// The vault surface `deleteMcpServer` needs to purge referenced keys.
pub trait McpVault {
    fn unset(&mut self, key: &str);
}

/// Live vault adapter over the persona's EXISTING vault.
///
/// TypeScript's `openPersonaVault` would generate an identity for a persona
/// that has none; the Rust engine never writes `identity.json` (a side effect
/// a delete should not have), so a persona with no vault has nothing to purge
/// and the delete still reports the referenced keys, exactly as the TS return
/// value does.
pub struct ExistingVault {
    vault: crate::vault::store::Vault,
}

impl ExistingVault {
    pub fn open(persona_dir: &Path) -> Option<ExistingVault> {
        crate::vault::resolve::open(persona_dir).map(|vault| ExistingVault { vault })
    }
}

impl McpVault for ExistingVault {
    fn unset(&mut self, key: &str) {
        let _ = self.vault.unset(key);
    }
}

/// What a delete did (`deleteMcpServer`'s result).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteResult {
    pub ok: bool,
    pub purged: Vec<String>,
    pub error: Option<String>,
}

/// `deleteMcpServer`: drop a server from the persona's registry.
///
/// `purge_secrets` also unsets the vault keys the entry referenced. Off by
/// default and asked for separately in the UI: the registry entry is
/// re-addable from notes, while the vault is the only copy of the credential.
///
/// `vault` is consulted only when purging actually has keys to remove.
pub fn delete_mcp_server(
    persona_dir: &Path,
    name: &str,
    purge_secrets: bool,
    vault: Option<&mut dyn McpVault>,
) -> Result<DeleteResult, String> {
    let registry = load_registry(persona_dir)?;
    let entry = registry.mcp_servers.get(name).cloned();
    let (next, removed) = remove_server(&registry, name);
    if !removed {
        return Ok(DeleteResult {
            ok: false,
            purged: Vec::new(),
            error: Some(format!("no such MCP server: '{name}'")),
        });
    }
    save_registry(persona_dir, &next)?;
    let Some(entry) = entry else {
        return Ok(DeleteResult {
            ok: true,
            purged: Vec::new(),
            error: None,
        });
    };
    if !purge_secrets {
        return Ok(DeleteResult {
            ok: true,
            purged: Vec::new(),
            error: None,
        });
    }
    let keys = referenced_vault_keys(&entry);
    if keys.is_empty() {
        return Ok(DeleteResult {
            ok: true,
            purged: Vec::new(),
            error: None,
        });
    }
    if let Some(vault) = vault {
        for key in &keys {
            vault.unset(key);
        }
    }
    Ok(DeleteResult {
        ok: true,
        purged: keys,
        error: None,
    })
}

/// [`delete_mcp_server`] with the live existing-vault adapter.
pub fn delete_mcp_server_live(
    persona_dir: &Path,
    name: &str,
    purge_secrets: bool,
) -> Result<DeleteResult, String> {
    let mut vault = ExistingVault::open(persona_dir);
    delete_mcp_server(
        persona_dir,
        name,
        purge_secrets,
        vault.as_mut().map(|v| v as &mut dyn McpVault),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn persona_dir(registry_json: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(body) = registry_json {
            fs::write(dir.path().join("mcp.json"), body).unwrap();
        }
        dir
    }

    /// A registry whose single server cannot possibly connect (the command
    /// does not exist) — if listing probed, this would throw or hang.
    const BROKEN: &str =
        r#"{"mcpServers":{"broken":{"transport":"stdio","command":"definitely-not-installed"}}}"#;
    const EMPTY: &str = r#"{"mcpServers":{}}"#;
    const REMOTE: &str = r#"{"mcpServers":{"remote":{"transport":"http","url":"https://example.invalid/mcp","auth":{"type":"header","header":"Authorization","valueRef":"MCP_REMOTE_TOKEN"}}}}"#;
    const TWO: &str = r#"{"mcpServers":{"a":{"transport":"stdio","command":"a"},"b":{"transport":"stdio","command":"b"}}}"#;

    struct RecordingProber {
        calls: Vec<(String, u64)>,
        answer: Result<usize, String>,
    }

    impl RecordingProber {
        fn ok(tools: usize) -> Self {
            RecordingProber {
                calls: Vec::new(),
                answer: Ok(tools),
            }
        }
        fn err(message: &str) -> Self {
            RecordingProber {
                calls: Vec::new(),
                answer: Err(message.to_string()),
            }
        }
    }

    impl McpProber for RecordingProber {
        fn count_tools(
            &mut self,
            _registry: &McpRegistry,
            name: &str,
            deadline_ms: u64,
        ) -> Result<usize, String> {
            self.calls.push((name.to_string(), deadline_ms));
            self.answer.clone()
        }
    }

    struct RecordingVault {
        unset: Vec<String>,
    }

    impl McpVault for RecordingVault {
        fn unset(&mut self, key: &str) {
            self.unset.push(key.to_string());
        }
    }

    #[test]
    fn list_reads_the_registry_without_probing_anything() {
        let dir = persona_dir(Some(BROKEN));
        let rows = list_mcp_servers(dir.path()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "broken");
        assert_eq!(rows[0].status, McpProbeStatus::Unknown);
        assert_eq!(rows[0].target.as_deref(), Some("definitely-not-installed"));
        assert_eq!(rows[0].transport, "stdio");
        assert_eq!(rows[0].auth.as_deref(), Some("none"));
        assert_eq!(rows[0].tools, None);
        assert_eq!(rows[0].detail, None);
        assert!(rows[0].secrets.is_empty());
    }

    #[test]
    fn a_persona_with_no_registry_file_has_no_servers_and_that_is_not_an_error() {
        let dir = persona_dir(None);
        assert!(list_mcp_servers(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn carries_the_vault_keys_an_entry_references_for_the_delete_confirm() {
        let dir = persona_dir(Some(REMOTE));
        let rows = list_mcp_servers(dir.path()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].secrets, vec!["MCP_REMOTE_TOKEN".to_string()]);
        assert_eq!(rows[0].auth.as_deref(), Some("header"));
        assert_eq!(
            rows[0].target.as_deref(),
            Some("https://example.invalid/mcp")
        );
        assert_eq!(rows[0].transport, "http");
    }

    #[test]
    fn target_joins_command_and_args_with_js_trim() {
        let dir = persona_dir(Some(
            r#"{"mcpServers":{"github":{"transport":"stdio","command":"npx","args":["-y","@modelcontextprotocol/server-github"]},"bare":{"transport":"stdio","command":"  uvx  "},"bom":{"transport":"stdio","command":"npx\uFEFF"},"remote":{"transport":"http","url":"https://example.invalid/mcp"}}}"#,
        ));
        let rows = list_mcp_servers(dir.path()).unwrap();
        let by_name: std::collections::BTreeMap<_, _> =
            rows.iter().map(|r| (r.name.as_str(), r)).collect();
        assert_eq!(
            by_name["github"].target.as_deref(),
            Some("npx -y @modelcontextprotocol/server-github")
        );
        // JS trim, not Rust: surrounding spaces go, and a trailing BOM with
        // them (Rust `str::trim` keeps U+FEFF).
        assert_eq!(by_name["bare"].target.as_deref(), Some("uvx"));
        assert_eq!(by_name["bom"].target.as_deref(), Some("npx"));
        assert_eq!(
            by_name["remote"].target.as_deref(),
            Some("https://example.invalid/mcp")
        );
    }

    #[test]
    fn rows_are_sorted_by_server_id_like_the_cli() {
        let dir = persona_dir(Some(
            r#"{"mcpServers":{"zeta":{"transport":"stdio","command":"z"},"alpha":{"transport":"stdio","command":"a"},"mid":{"transport":"stdio","command":"m"}}}"#,
        ));
        let names: Vec<String> = list_mcp_servers(dir.path())
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(names, vec!["alpha", "mid", "zeta"]);
    }

    #[test]
    fn a_malformed_registry_is_an_error_not_an_empty_list() {
        let dir = persona_dir(Some("not json"));
        let err = list_mcp_servers(dir.path()).unwrap_err();
        assert!(err.contains("mcp.json"), "{err}");
    }

    #[test]
    fn probe_reports_the_clients_own_error_rather_than_a_generic_failure() {
        let dir = persona_dir(Some(BROKEN));
        let mut prober = RecordingProber::err("command not found: definitely-not-installed");
        let result = probe_mcp_server_with(&mut prober, dir.path(), "broken", 8_000).unwrap();
        assert!(!result.ok);
        assert_eq!(result.tools, None);
        assert_eq!(result.detail, "command not found: definitely-not-installed");
        assert_ne!(result.detail, "unreachable");
        assert!(!result.detail.is_empty());
        assert_eq!(prober.calls, vec![("broken".to_string(), 8_000)]);
    }

    #[test]
    fn probe_counts_tools_as_proof_of_life() {
        let dir = persona_dir(Some(BROKEN));
        let mut prober = RecordingProber::ok(7);
        let result =
            probe_mcp_server_with(&mut prober, dir.path(), "broken", PROBE_DEADLINE_MS).unwrap();
        assert!(result.ok);
        assert_eq!(result.tools, Some(7));
        assert_eq!(result.detail, "7 tool(s)");
        assert_eq!(
            prober.calls,
            vec![("broken".to_string(), PROBE_DEADLINE_MS)]
        );
    }

    #[test]
    fn a_server_that_is_not_registered_says_so_and_does_not_touch_the_hub() {
        let dir = persona_dir(Some(EMPTY));
        let mut prober = RecordingProber::ok(1);
        let result =
            probe_mcp_server_with(&mut prober, dir.path(), "ghost", PROBE_DEADLINE_MS).unwrap();
        assert!(!result.ok);
        assert_eq!(result.tools, None);
        assert_eq!(result.detail, "not registered");
        assert!(prober.calls.is_empty());
    }

    // --- the live prober ---------------------------------------------------

    #[test]
    fn the_live_prober_reports_a_missing_command_as_unreachable() {
        let dir = persona_dir(Some(BROKEN));
        let result = probe_mcp_server_live(dir.path(), "broken", 2_000).unwrap();
        assert!(!result.ok);
        assert_eq!(result.tools, None);
        assert!(
            result.detail.contains("definitely-not-installed"),
            "the client's own error, got {:?}",
            result.detail
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_live_prober_says_no_answer_when_the_server_never_answers() {
        // `sleep` never reads or answers the JSON-RPC handshake: the probe
        // runs out of its deadline and reports the screen's own wording.
        let dir = persona_dir(Some(
            r#"{"mcpServers":{"mute":{"transport":"stdio","command":"sleep","args":["5"]}}}"#,
        ));
        let result = probe_mcp_server_live(dir.path(), "mute", 1_000).unwrap();
        assert!(!result.ok);
        assert_eq!(result.tools, None);
        assert_eq!(result.detail, "no answer in 1s");
    }

    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        path.display().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn the_live_prober_deadline_holds_when_the_server_keeps_chatting() {
        // A server that never answers the request but sends a notification
        // every 300ms: the deadline is for the WHOLE probe, so the stream of
        // messages cannot keep it on `probing`.
        let dir = persona_dir(None);
        let file = script(
            dir.path(),
            "chatty.sh",
            r#"while :; do
  IFS= read -r -t 0.3 line
  st=$?
  if [ $st -gt 128 ]; then
    printf '{"jsonrpc":"2.0","method":"notifications/message","params":{}}\n'
  elif [ $st -ne 0 ]; then
    break
  fi
done
"#,
        );
        let registry = format!(
            r#"{{"mcpServers":{{"chatty":{{"transport":"stdio","command":"bash","args":["{file}"]}}}}}}"#
        );
        fs::write(dir.path().join("mcp.json"), registry).unwrap();
        let started = std::time::Instant::now();
        let result = probe_mcp_server_live(dir.path(), "chatty", 1_000).unwrap();
        assert!(!result.ok);
        assert_eq!(result.tools, None);
        assert_eq!(result.detail, "no answer in 1s");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "kept probing past the deadline: {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_live_prober_deadline_is_shared_across_the_handshake_and_tools_list() {
        // Each answer arrives inside the window on its own (0.8s), but the two
        // together run past the 1s deadline: the probe must say no answer.
        let dir = persona_dir(None);
        let file = script(
            dir.path(),
            "slow.sh",
            r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
      sleep 0.8
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"slow","version":"1"}}}\n' "$id" ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
      sleep 0.8
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id" ;;
  esac
done
"#,
        );
        let registry = format!(
            r#"{{"mcpServers":{{"slow":{{"transport":"stdio","command":"bash","args":["{file}"]}}}}}}"#
        );
        fs::write(dir.path().join("mcp.json"), registry).unwrap();
        let result = probe_mcp_server_live(dir.path(), "slow", 1_000).unwrap();
        assert!(!result.ok);
        assert_eq!(result.tools, None);
        assert_eq!(result.detail, "no answer in 1s");
    }

    #[test]
    fn the_live_prober_says_no_answer_when_an_http_server_never_replies() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Accept and hold every connection open without ever writing a byte.
        let held = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let keep = std::sync::Arc::clone(&held);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                keep.lock().unwrap().push(stream);
            }
        });
        let dir = persona_dir(Some(&format!(
            r#"{{"mcpServers":{{"hang":{{"transport":"http","url":"http://{addr}/mcp"}}}}}}"#
        )));
        let started = std::time::Instant::now();
        let result = probe_mcp_server_live(dir.path(), "hang", 1_000).unwrap();
        assert!(!result.ok);
        assert_eq!(result.tools, None);
        assert_eq!(result.detail, "no answer in 1s");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "kept probing past the deadline: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_timeout_wording_matches_math_round() {
        assert_eq!(no_answer_detail(10_000), "no answer in 10s");
        assert_eq!(no_answer_detail(8_000), "no answer in 8s");
        assert_eq!(no_answer_detail(8_500), "no answer in 9s");
        assert_eq!(no_answer_detail(500), "no answer in 1s");
        assert_eq!(no_answer_detail(499), "no answer in 0s");
    }

    #[test]
    fn delete_removes_the_entry_and_leaves_the_others_alone() {
        let dir = persona_dir(Some(TWO));
        let result = delete_mcp_server(dir.path(), "a", false, None).unwrap();
        assert_eq!(
            result,
            DeleteResult {
                ok: true,
                purged: Vec::new(),
                error: None
            }
        );
        let names: Vec<String> = list_mcp_servers(dir.path())
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(names, vec!["b"]);
    }

    #[test]
    fn keeps_the_vault_secrets_unless_purging_is_asked_for() {
        let dir = persona_dir(Some(REMOTE));
        let mut vault = RecordingVault { unset: Vec::new() };
        let result = delete_mcp_server(dir.path(), "remote", false, Some(&mut vault)).unwrap();
        assert_eq!(result.purged, Vec::<String>::new());
        assert!(vault.unset.is_empty());
        assert!(list_mcp_servers(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn purging_unsets_every_referenced_key_and_reports_them() {
        let dir = persona_dir(Some(REMOTE));
        let mut vault = RecordingVault { unset: Vec::new() };
        let result = delete_mcp_server(dir.path(), "remote", true, Some(&mut vault)).unwrap();
        assert!(result.ok);
        assert_eq!(result.purged, vec!["MCP_REMOTE_TOKEN".to_string()]);
        assert_eq!(vault.unset, vec!["MCP_REMOTE_TOKEN".to_string()]);
        assert!(result.error.is_none());
    }

    #[test]
    fn purging_a_server_with_no_referenced_keys_does_not_open_the_vault() {
        let dir = persona_dir(Some(TWO));
        // No vault passed: an entry with no keys must not demand one.
        let result = delete_mcp_server(dir.path(), "a", true, None).unwrap();
        assert!(result.ok);
        assert!(result.purged.is_empty());
    }

    #[test]
    fn deleting_something_that_is_not_there_is_an_error_not_a_silent_success() {
        let dir = persona_dir(Some(EMPTY));
        let result = delete_mcp_server(dir.path(), "ghost", false, None).unwrap();
        assert!(!result.ok);
        assert!(result.purged.is_empty());
        assert!(result.error.unwrap().contains("ghost"));
    }

    #[test]
    fn the_missing_server_error_is_the_exact_ts_message() {
        let dir = persona_dir(Some(EMPTY));
        let result = delete_mcp_server(dir.path(), "ghost", false, None).unwrap();
        assert_eq!(result.error.as_deref(), Some("no such MCP server: 'ghost'"));
    }

    #[test]
    fn delete_round_trips_a_registry_that_other_readers_can_parse() {
        let dir: tempfile::TempDir = persona_dir(Some(REMOTE));
        delete_mcp_server(dir.path(), "remote", false, None).unwrap();
        let raw = fs::read_to_string(dir.path().join("mcp.json")).unwrap();
        // Whatever was written parses back as an empty registry.
        let parsed = crate::mcp_registry::parse_registry(&raw).unwrap();
        assert!(parsed.mcp_servers.is_empty());
    }

    /// The live adapter only opens a vault that already exists, and never
    /// provisions a persona as a side effect of a delete.
    #[test]
    fn live_vault_does_not_provision_an_identity() {
        let dir: tempfile::TempDir = persona_dir(Some(REMOTE));
        let root: PathBuf = dir.path().to_path_buf();
        let result = delete_mcp_server_live(&root, "remote", true).unwrap();
        assert!(result.ok);
        assert!(!root.join("identity.json").exists());
        assert!(!root.join("vault.sqlite").exists());
    }

    /// `nsecEncode(Uint8Array [1, 2, ..., 32])` (lib/vault.ts test vector): the
    /// identity whose vault key is `[1, 2, ..., 32]`.
    const NSEC_1_TO_32: &str = "nsec1qypqxpq9qcrsszg2pvxq6rs0zqg3yyc5z5tpwxqergd3c8g7rusqpqcc2y";

    #[test]
    fn purging_through_the_live_vault_removes_only_the_referenced_keys() {
        let dir: tempfile::TempDir = persona_dir(Some(REMOTE));
        let root = dir.path();
        fs::write(
            root.join("identity.json"),
            format!("{{\n  \"nsec\": \"{NSEC_1_TO_32}\"\n}}\n"),
        )
        .unwrap();
        fs::write(root.join("vault.sqlite"), b"").unwrap();
        let key: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
        {
            let vault = crate::vault::store::Vault::open_existing(root, &key).unwrap();
            vault.set("MCP_REMOTE_TOKEN", "secret-value").unwrap();
            vault.set("UNRELATED", "keep-me").unwrap();
        }

        let result = delete_mcp_server_live(root, "remote", true).unwrap();
        assert!(result.ok);
        assert_eq!(result.purged, vec!["MCP_REMOTE_TOKEN".to_string()]);

        let vault = crate::vault::store::Vault::open_existing(root, &key).unwrap();
        assert_eq!(vault.list().unwrap(), vec!["UNRELATED".to_string()]);
        assert!(list_mcp_servers(root).unwrap().is_empty());
    }
}
