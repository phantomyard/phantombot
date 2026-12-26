//! The live MCP screen's row handlers (`loadMcpServers` / `probeOneMcpServer`
//! / `removeOneMcpServer` in `src/tui/App.tsx`), R8b.
//!
//! The data path itself is [`super::app_mcp`]: load from the registry, patch
//! a probed row by name, delete behind two separate confirms. This module is
//! the runtime end of it — what the screen's keys and the Configure row start:
//!
//! - Opening Configure → MCP clears the rows and reads the registry off disk
//!   ([`load_mcp_servers`]); an unreadable registry lands its notice, never a
//!   silently empty list.
//! - `t` / `a` ([`super::mcp::McpAction::Test`] / `TestAll`) flip the row to
//!   `probing` at once and run the probe on its own `tui-mcp-probe` worker
//!   (the probe reaches a stdio child or an HTTP endpoint under its own
//!   deadline); the verdict lands by name when the worker wakes the loop.
//!   [`LiveMcpProbe`] is that worker's probe — a fresh hub over the persona's
//!   registry and EXISTING vault, closed before it returns.
//! - `d` ([`super::mcp::McpAction::Delete`]) runs [`start_remove_mcp_server`]:
//!   the delete confirm, the separate vault-purge confirm when the row
//!   references secrets, then the registry write on the flow's `tui-flow`
//!   thread. A row that was removed leaves the screen's list on the loop
//!   ([`ScreenQuestion::McpRowRemoved`](super::question_queue::ScreenQuestion::McpRowRemoved)),
//!   before the flow's `FlowDone` notice lands.
//!
//! Nothing here touches the terminal: the confirms go through
//! [`QuestionBridge`] (the screen bridge in the running app, canned answers in
//! a test) and the registry through [`super::mcp_flow`].

use std::path::{Path, PathBuf};

use super::app_flow::start_flow;
use super::app_mcp::{self, McpRowHost, McpRowIo};
use super::app_questions::QuestionBridge;
use super::app_shell::Shell;
use super::confirm::ConfirmRequest;
use super::mcp::McpServerRow;
use super::mcp_flow::{self, DeleteResult, ProbeResult};
use super::question_queue::QuestionPump;

/// The probe behind a row's `t` / `a`: the live hub in the app, a scripted
/// answer in a test. It runs on a `tui-mcp-probe` worker, so it is `Send +
/// Sync`.
pub trait McpProbe: Send + Sync + 'static {
    fn probe(&self, persona_dir: &Path, name: &str) -> Result<ProbeResult, String>;
}

/// The production probe: [`mcp_flow::probe_mcp_server_live`] under the
/// screen's own deadline.
pub struct LiveMcpProbe;

impl McpProbe for LiveMcpProbe {
    fn probe(&self, persona_dir: &Path, name: &str) -> Result<ProbeResult, String> {
        mcp_flow::probe_mcp_server_live(persona_dir, name, mcp_flow::PROBE_DEADLINE_MS)
    }
}

/// The rows' I/O: the persona's registry on disk, one probe and one delete.
struct LiveMcpRowIo;

impl McpRowIo for LiveMcpRowIo {
    fn list(&mut self, persona_dir: &Path) -> Result<Vec<McpServerRow>, String> {
        mcp_flow::list_mcp_servers(persona_dir)
    }

    fn probe(&mut self, persona_dir: &Path, name: &str) -> Result<ProbeResult, String> {
        mcp_flow::probe_mcp_server_live(persona_dir, name, mcp_flow::PROBE_DEADLINE_MS)
    }

    fn delete(
        &mut self,
        persona_dir: &Path,
        name: &str,
        purge_secrets: bool,
    ) -> Result<DeleteResult, String> {
        mcp_flow::delete_mcp_server_live(persona_dir, name, purge_secrets)
    }
}

/// `loadMcpServers`: read the persona's registry off disk into the screen's
/// rows. An unreadable registry is NOT an empty one — the rows go empty and
/// the returned notice says so (`mcp registry unreadable: <message>`);
/// silently painting "none registered" would invite the user to re-add
/// servers that are already there.
pub fn load_mcp_servers(
    rows: &mut Option<Vec<McpServerRow>>,
    persona_dir: &Path,
) -> Option<String> {
    /// The app's host end: `setNotice` lands on the notice bar and there is
    /// no refresh to do for a read.
    struct NoticeHost {
        notice: Option<String>,
    }
    impl McpRowHost for NoticeHost {
        fn ask_confirm(&mut self, _request: ConfirmRequest) -> bool {
            false
        }
        fn set_notice(&mut self, notice: &str) {
            self.notice = Some(notice.to_string());
        }
        fn refresh(&mut self) {}
    }

    let mut io = LiveMcpRowIo;
    let mut host = NoticeHost { notice: None };
    app_mcp::load_mcp_servers(&mut io, &mut host, persona_dir, rows);
    host.notice
}

/// The flow end of `removeOneMcpServer`: the confirms go through the app's
/// question bridge, the notice is what the flow returns to `FlowDone`, and
/// the refresh is `FlowDone`'s own (`finally { setPrompting(false); await
/// refresh(); }`), so `refresh` here is a no-op.
struct FlowRowHost<'q, 'b> {
    bridge: &'q mut QuestionBridge<'b>,
    notice: String,
}

impl McpRowHost for FlowRowHost<'_, '_> {
    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
        self.bridge.ask_confirm(request)
    }

    fn set_notice(&mut self, notice: &str) {
        self.notice = notice.to_string();
    }

    fn refresh(&mut self) {}
}

/// `removeOneMcpServer`: the delete confirm, the separate vault-purge confirm
/// when the row references secrets, then the registry write — on the row's
/// `tui-flow` thread.
///
/// `rows` is the screen's list as the key saw it: the purge confirm names the
/// secrets that row references (`mcpServers?.find(r => r.name === name)`). A
/// row that was removed leaves the screen's list with
/// `ScreenQuestion::McpRowRemoved` before the `FlowDone` notice lands, the way
/// `setMcpServers(rows => rows?.filter(...))` runs before `setNotice`.
pub fn start_remove_mcp_server(
    shell: &mut Shell,
    target_persona: &str,
    target_dir: &str,
    rows: Vec<McpServerRow>,
    name: &str,
    wake: impl Fn() + Send + 'static,
) -> Option<QuestionPump> {
    let persona = target_persona.to_string();
    let dir = PathBuf::from(target_dir);
    let name = name.to_string();
    start_flow(shell, "mcp", wake, move |questions| {
        let mut held = Some(rows);
        let mut io = LiveMcpRowIo;
        let notice = {
            let mut bridge = QuestionBridge::new(questions);
            let mut host = FlowRowHost {
                bridge: &mut bridge,
                notice: String::new(),
            };
            app_mcp::remove_one_mcp_server(&mut io, &mut host, &persona, &dir, &name, &mut held);
            host.notice
        };
        let removed = held
            .as_ref()
            .map(|list| !list.iter().any(|row| row.name == name))
            .unwrap_or(false);
        if removed {
            questions.mcp_row_removed(&name);
        }
        notice
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::RouterOptions;
    use crate::tui::app_dispatch::HostCommand;
    use crate::tui::mcp::McpProbeStatus;
    use crate::tui::question_queue::ScreenQuestion;

    const TWO: &str = r#"{"mcpServers":{"a":{"transport":"stdio","command":"a"},"b":{"transport":"http","url":"https://example.invalid/mcp","auth":{"type":"header","header":"Authorization","valueRef":"MCP_B_TOKEN"}}}}"#;

    fn persona_dir(body: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(body) = body {
            std::fs::write(dir.path().join("mcp.json"), body).unwrap();
        }
        dir
    }

    fn shell() -> Shell {
        Shell::new(RouterOptions {
            start_persona: Some("lena".to_string()),
            default_persona: "lena".to_string(),
            ..Default::default()
        })
    }

    fn rows_on(dir: &Path) -> Vec<McpServerRow> {
        mcp_flow::list_mcp_servers(dir).expect("the registry reads")
    }

    // -- load ---------------------------------------------------------------

    #[test]
    fn load_reads_the_registry_into_the_rows() {
        let dir = persona_dir(Some(TWO));
        let mut rows = None;
        let notice = load_mcp_servers(&mut rows, dir.path());
        assert_eq!(notice, None);
        let rows = rows.expect("the rows were read");
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        assert!(rows.iter().all(|r| r.status == McpProbeStatus::Unknown));
        assert_eq!(rows[1].secrets, vec!["MCP_B_TOKEN"]);
    }

    #[test]
    fn load_with_no_registry_file_reads_as_no_servers() {
        // `loadRegistry` answers an empty registry for a persona that never
        // registered one: an empty list, not a notice.
        let dir = persona_dir(None);
        let mut rows = Some(vec![McpServerRow {
            name: "stale".to_string(),
            transport: "stdio".to_string(),
            auth: None,
            target: None,
            tools: None,
            status: McpProbeStatus::Ok,
            detail: None,
            secrets: Vec::new(),
        }]);
        assert_eq!(load_mcp_servers(&mut rows, dir.path()), None);
        assert_eq!(
            rows,
            Some(Vec::new()),
            "the previous persona's rows are gone"
        );
    }

    #[test]
    fn an_unreadable_registry_empties_the_rows_and_says_so() {
        let dir = persona_dir(Some("{not json"));
        let mut rows = None;
        let notice = load_mcp_servers(&mut rows, dir.path()).expect("a notice says so");
        assert_eq!(rows, Some(Vec::new()));
        assert!(
            notice.starts_with("mcp registry unreadable: "),
            "got {notice:?}"
        );
    }

    // -- remove -------------------------------------------------------------

    #[test]
    fn a_declined_delete_writes_nothing_and_lands_no_notice() {
        let dir = persona_dir(Some(TWO));
        let mut sh = shell();
        sh.router.set_notice("kept");
        let pump = start_remove_mcp_server(
            &mut sh,
            "lena",
            dir.path().to_str().unwrap(),
            rows_on(dir.path()),
            "a",
            || {},
        )
        .expect("the row starts");
        assert!(sh.router.prompting());

        let question = pump.next_question().expect("the confirm is asked");
        let ScreenQuestion::Confirm(request) = &question else {
            panic!("expected a Confirm screen, got {question:?}");
        };
        assert_eq!(request.title, "Remove MCP server 'a' from lena?");
        assert!(request.danger);
        assert!(sh.park_question(question));

        assert!(pump.answer_command(&HostCommand::Confirm(false)));
        let done = pump.next_question().expect("the row ends");
        assert_eq!(done, ScreenQuestion::FlowDone(String::new()));
        assert!(sh.park_question(done));

        assert_eq!(sh.router.notice(), Some("kept"), "a no says nothing");
        assert!(!sh.router.prompting());
        let names: Vec<String> = rows_on(dir.path()).into_iter().map(|r| r.name).collect();
        assert_eq!(names, vec!["a", "b"], "the registry is untouched");
        assert!(sh.mcp_servers.is_none(), "no row was dropped");
    }

    #[test]
    fn a_delete_with_secrets_asks_the_purge_confirm_and_drops_the_row() {
        let dir = persona_dir(Some(TWO));
        let mut sh = shell();
        sh.mcp_servers = Some(rows_on(dir.path()));
        let screen_rows = rows_on(dir.path());
        let pump = start_remove_mcp_server(
            &mut sh,
            "lena",
            dir.path().to_str().unwrap(),
            screen_rows,
            "b",
            || {},
        )
        .expect("the row starts");

        let first = pump.next_question().expect("the delete confirm");
        assert!(sh.park_question(first));
        assert!(pump.answer_command(&HostCommand::Confirm(true)));

        let second = pump.next_question().expect("the purge confirm");
        let ScreenQuestion::Confirm(request) = &second else {
            panic!("expected a Confirm screen, got {second:?}");
        };
        assert_eq!(request.title, "Also delete b's 1 vault secret(s)?");
        assert_eq!(
            request.consequence.summary.as_deref(),
            Some("MCP_B_TOKEN are erased from the vault")
        );
        assert!(sh.park_question(second));
        assert!(pump.answer_command(&HostCommand::Confirm(true)));

        // The row leaves the list before the notice lands.
        let removed = pump.next_question().expect("the row is dropped");
        assert_eq!(removed, ScreenQuestion::McpRowRemoved("b".to_string()));
        assert!(sh.park_question(removed));
        let rows = sh.mcp_servers.as_ref().expect("the rows stay loaded");
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["a"]);

        let done = pump.next_question().expect("the row ends");
        assert_eq!(
            done,
            ScreenQuestion::FlowDone("removed b · purged MCP_B_TOKEN".to_string())
        );
        assert!(sh.park_question(done));
        assert_eq!(sh.router.notice(), Some("removed b · purged MCP_B_TOKEN"));
        assert!(!sh.router.prompting());
        let names: Vec<String> = rows_on(dir.path()).into_iter().map(|r| r.name).collect();
        assert_eq!(names, vec!["a"], "the registry lost the entry");
    }

    #[test]
    fn a_delete_without_secrets_never_asks_the_purge_question() {
        let dir = persona_dir(Some(TWO));
        let mut sh = shell();
        let pump = start_remove_mcp_server(
            &mut sh,
            "lena",
            dir.path().to_str().unwrap(),
            rows_on(dir.path()),
            "a",
            || {},
        )
        .expect("the row starts");

        let first = pump.next_question().expect("the delete confirm");
        assert!(sh.park_question(first));
        assert!(pump.answer_command(&HostCommand::Confirm(true)));

        let removed = pump.next_question().expect("the row is dropped");
        assert_eq!(removed, ScreenQuestion::McpRowRemoved("a".to_string()));
        let done = pump.next_question().expect("the row ends");
        assert_eq!(done, ScreenQuestion::FlowDone("removed a".to_string()));
    }
}
