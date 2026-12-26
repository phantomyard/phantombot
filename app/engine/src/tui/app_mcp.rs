//! The MCP screen's data path (`src/tui/App.tsx`: `loadMcpServers`,
//! `probeOneMcpServer`, `removeOneMcpServer`), R8b.
//!
//! Listing and probing are separate on purpose — see `mcp_flow`: the screen
//! paints the full registry list before a single server is contacted, so a
//! hung server cannot stop the user seeing (or deleting) it. The row bridge
//! keeps the screen's two rules: a probe answers into the row that ASKED
//! (matched by name, never index — a probe landing after a delete must not
//! write onto whatever row slid into that slot), and the vault keys are
//! purged only on a second, separate yes.

use std::path::Path;

use super::confirm::{ConfirmRequest, Consequence};
use super::mcp::{McpProbeStatus, McpServerRow};
use super::mcp_flow::{DeleteResult, ProbeResult};

// ---------------------------------------------------------------------------
// The seams
// ---------------------------------------------------------------------------

/// The I/O the rows go to: the registry list, one probe and one delete.
/// The live implementation is `mcp_flow::list_mcp_servers`,
/// `mcp_flow::probe_mcp_server_with` and `mcp_flow::delete_mcp_server_live`.
pub trait McpRowIo {
    fn list(&mut self, persona_dir: &Path) -> Result<Vec<McpServerRow>, String>;
    fn probe(&mut self, persona_dir: &Path, name: &str) -> Result<ProbeResult, String>;
    fn delete(
        &mut self,
        persona_dir: &Path,
        name: &str,
        purge_secrets: bool,
    ) -> Result<DeleteResult, String>;
}

/// The app callbacks the rows reach: the confirm screen (`askConfirmValue`),
/// the notice bar (`setNotice`) and the post-write snapshot refresh
/// (`refresh`, which re-takes the Configure row's count).
pub trait McpRowHost {
    fn ask_confirm(&mut self, request: ConfirmRequest) -> bool;
    fn set_notice(&mut self, notice: &str);
    fn refresh(&mut self);
}

// ---------------------------------------------------------------------------
// Confirm requests
// ---------------------------------------------------------------------------

fn consequence(summary: String, detail: String) -> Consequence {
    Consequence {
        summary: Some(summary),
        detail: Some(detail),
        long_running: false,
        restarts: false,
    }
}

/// The delete confirm: the registry entry is deleted from the persona's
/// `mcp.json`; the server itself keeps running wherever it runs.
pub fn remove_confirm(persona: &str, name: &str) -> ConfirmRequest {
    ConfirmRequest {
        title: format!("Remove MCP server '{name}' from {persona}?"),
        consequence: consequence(
            format!("{persona} loses every tool this server provides"),
            format!(
                "The registry entry is deleted from {persona}'s mcp.json. \
                 Nothing else changes: the server itself keeps running wherever \
                 it runs, and it can be registered again with `phantombot mcp add`."
            ),
        ),
        danger: true,
        confirm_name: None,
    }
}

/// The second, separate yes: the vault is the only copy of these values, so
/// they are erased only when the user asks for it by name.
pub fn purge_secrets_confirm(name: &str, secrets: &[String]) -> ConfirmRequest {
    ConfirmRequest {
        title: format!("Also delete {name}'s {} vault secret(s)?", secrets.len()),
        consequence: consequence(
            format!("{} are erased from the vault", secrets.join(", ")),
            "The vault is the only copy of these values, so this cannot be \
             undone. Say no to keep them — an unreferenced secret is inert, \
             and it is what you need to register this server again."
                .to_string(),
        ),
        danger: true,
        confirm_name: None,
    }
}

// ---------------------------------------------------------------------------
// The rows
// ---------------------------------------------------------------------------

/// Patch the row named `name`, if the list has been read and still holds it.
fn patch_row(
    rows: &mut Option<Vec<McpServerRow>>,
    name: &str,
    patch: impl FnOnce(&mut McpServerRow),
) {
    if let Some(list) = rows.as_mut() {
        if let Some(row) = list.iter_mut().find(|r| r.name == name) {
            patch(row);
        }
    }
}

/// `loadMcpServers`: read the registry off disk. An unreadable registry is NOT
/// an empty one — the list goes empty and the notice says so; silently
/// painting "none registered" would invite the user to re-add servers that
/// are already there.
pub fn load_mcp_servers(
    io: &mut dyn McpRowIo,
    host: &mut dyn McpRowHost,
    persona_dir: &Path,
    rows: &mut Option<Vec<McpServerRow>>,
) {
    match io.list(persona_dir) {
        Ok(list) => *rows = Some(list),
        Err(message) => {
            *rows = Some(Vec::new());
            host.set_notice(&format!("mcp registry unreadable: {message}"));
        }
    }
}

/// `probeOneMcpServer`, first half: the row flips to `probing` so the user can
/// see which one is being waited on. Rows are matched by name, never index.
///
/// The probe itself runs between this and [`finish_probe`] — on a worker when
/// the runtime hits the network — so the rows are not held for the duration
/// and the screen stays live.
pub fn start_probe(rows: &mut Option<Vec<McpServerRow>>, name: &str) {
    patch_row(rows, name, |row| {
        row.status = McpProbeStatus::Probing;
        row.detail = None;
    });
}

/// `probeOneMcpServer`, second half: patch the verdict into the row that asked
/// for it. A row deleted while the probe was out stays deleted — the patch
/// finds nothing by name.
pub fn finish_probe(
    rows: &mut Option<Vec<McpServerRow>>,
    name: &str,
    result: Result<ProbeResult, String>,
) {
    match result {
        Ok(result) => {
            let status = if result.ok {
                McpProbeStatus::Ok
            } else {
                McpProbeStatus::Bad
            };
            let detail = Some(result.detail.clone());
            let tools = result.tools;
            patch_row(rows, name, |row| {
                row.status = status;
                row.detail = detail;
                // `result.tools === undefined` leaves the previous count alone.
                if let Some(count) = tools {
                    row.tools = Some(count);
                }
            });
        }
        Err(message) => {
            let detail = Some(message.clone());
            patch_row(rows, name, |row| {
                row.status = McpProbeStatus::Bad;
                row.detail = detail;
            });
        }
    }
}

/// `probeOneMcpServer` end to end when the probe can run inline:
/// [`start_probe`], the I/O, [`finish_probe`].
pub fn probe_one_mcp_server(
    io: &mut dyn McpRowIo,
    persona_dir: &Path,
    name: &str,
    rows: &mut Option<Vec<McpServerRow>>,
) {
    start_probe(rows, name);
    let result = io.probe(persona_dir, name);
    finish_probe(rows, name, result);
}

/// `removeOneMcpServer`: delete on confirm, purge the vault keys only on a
/// second, separate yes, then drop the row and refresh the snapshot so the
/// Configure row's count stops describing the pre-delete list.
pub fn remove_one_mcp_server(
    io: &mut dyn McpRowIo,
    host: &mut dyn McpRowHost,
    target_persona: &str,
    target_dir: &Path,
    name: &str,
    rows: &mut Option<Vec<McpServerRow>>,
) {
    let secrets: Vec<String> = rows
        .as_ref()
        .and_then(|list| list.iter().find(|r| r.name == name))
        .map(|row| row.secrets.clone())
        .unwrap_or_default();
    if !host.ask_confirm(remove_confirm(target_persona, name)) {
        return;
    }
    let purge_secrets =
        !secrets.is_empty() && host.ask_confirm(purge_secrets_confirm(name, &secrets));
    match io.delete(target_dir, name, purge_secrets) {
        Ok(result) => {
            if !result.ok {
                let message = result
                    .error
                    .unwrap_or_else(|| format!("could not remove {name}"));
                host.set_notice(&message);
                return;
            }
            if let Some(list) = rows.as_mut() {
                list.retain(|r| r.name != name);
            }
            let notice = if result.purged.is_empty() {
                format!("removed {name}")
            } else {
                format!("removed {name} · purged {}", result.purged.join(", "))
            };
            host.set_notice(&notice);
            host.refresh();
        }
        Err(message) => host.set_notice(&format!("could not remove {name}: {message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- fakes -------------------------------------------------------------

    struct FakeIo {
        list: Result<Vec<McpServerRow>, String>,
        probe: Result<ProbeResult, String>,
        delete: Result<DeleteResult, String>,
        deleted: Vec<(String, bool)>,
    }

    impl FakeIo {
        fn new() -> Self {
            FakeIo {
                list: Ok(Vec::new()),
                probe: Ok(ProbeResult {
                    ok: true,
                    tools: Some(3),
                    detail: "3 tool(s)".to_string(),
                }),
                delete: Ok(DeleteResult {
                    ok: true,
                    purged: Vec::new(),
                    error: None,
                }),
                deleted: Vec::new(),
            }
        }

        fn with_rows(rows: Vec<McpServerRow>) -> Self {
            let mut io = FakeIo::new();
            io.list = Ok(rows);
            io
        }
    }

    impl McpRowIo for FakeIo {
        fn list(&mut self, _persona_dir: &Path) -> Result<Vec<McpServerRow>, String> {
            self.list.clone()
        }
        fn probe(&mut self, _persona_dir: &Path, _name: &str) -> Result<ProbeResult, String> {
            self.probe.clone()
        }
        fn delete(
            &mut self,
            _persona_dir: &Path,
            name: &str,
            purge_secrets: bool,
        ) -> Result<DeleteResult, String> {
            self.deleted.push((name.to_string(), purge_secrets));
            self.delete.clone()
        }
    }

    struct FakeHost {
        answers: Vec<bool>,
        confirms: Vec<ConfirmRequest>,
        notices: Vec<String>,
        refreshes: usize,
    }

    impl FakeHost {
        fn new(answers: &[bool]) -> Self {
            FakeHost {
                answers: answers.to_vec(),
                confirms: Vec::new(),
                notices: Vec::new(),
                refreshes: 0,
            }
        }
    }

    impl McpRowHost for FakeHost {
        fn ask_confirm(&mut self, request: ConfirmRequest) -> bool {
            self.confirms.push(request);
            if self.answers.is_empty() {
                false
            } else {
                self.answers.remove(0)
            }
        }
        fn set_notice(&mut self, notice: &str) {
            self.notices.push(notice.to_string());
        }
        fn refresh(&mut self) {
            self.refreshes += 1;
        }
    }

    fn row(name: &str, status: McpProbeStatus, secrets: &[&str]) -> McpServerRow {
        McpServerRow {
            name: name.to_string(),
            transport: "stdio".to_string(),
            auth: None,
            target: Some("uvx mcp-server".to_string()),
            tools: None,
            status,
            detail: None,
            secrets: secrets.iter().map(|s| s.to_string()).collect(),
        }
    }

    // -- load ---------------------------------------------------------------

    #[test]
    fn load_reads_the_registry_into_the_rows() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::with_rows(vec![row("alpha", McpProbeStatus::Unknown, &[])]);
        let mut host = FakeHost::new(&[]);
        let mut rows = None;
        load_mcp_servers(&mut io, &mut host, dir, &mut rows);
        let list = rows.expect("rows set");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "alpha");
        assert!(host.notices.is_empty());
    }

    #[test]
    fn an_unreadable_registry_empties_the_rows_and_says_so() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        io.list = Err("bad json".to_string());
        let mut host = FakeHost::new(&[]);
        let mut rows = None;
        load_mcp_servers(&mut io, &mut host, dir, &mut rows);
        assert_eq!(rows, Some(Vec::new()));
        assert_eq!(host.notices, vec!["mcp registry unreadable: bad json"]);
    }

    // -- probe --------------------------------------------------------------

    #[test]
    fn probe_patches_the_named_row_to_ok_with_its_tools_and_detail() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        let mut rows = Some(vec![
            row("alpha", McpProbeStatus::Unknown, &[]),
            row("beta", McpProbeStatus::Unknown, &[]),
        ]);
        probe_one_mcp_server(&mut io, dir, "beta", &mut rows);
        let list = rows.unwrap();
        assert_eq!(list[0].status, McpProbeStatus::Unknown);
        assert_eq!(list[1].status, McpProbeStatus::Ok);
        assert_eq!(list[1].tools, Some(3));
        assert_eq!(list[1].detail.as_deref(), Some("3 tool(s)"));
    }

    #[test]
    fn probe_without_a_tool_count_leaves_the_previous_one() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        io.probe = Ok(ProbeResult {
            ok: false,
            tools: None,
            detail: "401 Unauthorized".to_string(),
        });
        let mut rows = Some(vec![row("alpha", McpProbeStatus::Unknown, &[])]);
        rows.as_mut().unwrap()[0].tools = Some(9);
        probe_one_mcp_server(&mut io, dir, "alpha", &mut rows);
        let list = rows.unwrap();
        assert_eq!(list[0].status, McpProbeStatus::Bad);
        assert_eq!(list[0].detail.as_deref(), Some("401 Unauthorized"));
        assert_eq!(list[0].tools, Some(9));
    }

    #[test]
    fn a_failing_probe_marks_the_row_bad_with_the_message() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        io.probe = Err("boom".to_string());
        let mut rows = Some(vec![row("alpha", McpProbeStatus::Unknown, &[])]);
        probe_one_mcp_server(&mut io, dir, "alpha", &mut rows);
        let list = rows.unwrap();
        assert_eq!(list[0].status, McpProbeStatus::Bad);
        assert_eq!(list[0].detail.as_deref(), Some("boom"));
    }

    #[test]
    fn a_probe_for_a_deleted_row_touches_nothing() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        let mut rows = Some(vec![row("beta", McpProbeStatus::Unknown, &[])]);
        probe_one_mcp_server(&mut io, dir, "alpha", &mut rows);
        assert_eq!(rows.unwrap()[0].status, McpProbeStatus::Unknown);
    }

    #[test]
    fn a_probe_in_flight_shows_probing_and_a_deleted_row_gets_no_verdict() {
        let mut rows = Some(vec![
            row("alpha", McpProbeStatus::Unknown, &[]),
            row("beta", McpProbeStatus::Unknown, &[]),
        ]);
        start_probe(&mut rows, "alpha");
        // The row is painted probing while the probe is still out.
        {
            let list = rows.as_ref().unwrap();
            assert_eq!(list[0].status, McpProbeStatus::Probing);
            assert_eq!(list[0].detail, None);
            assert_eq!(list[1].status, McpProbeStatus::Unknown);
        }
        // A delete lands between the two halves: the row is gone by name.
        rows.as_mut().unwrap().retain(|r| r.name != "alpha");
        finish_probe(
            &mut rows,
            "alpha",
            Ok(ProbeResult {
                ok: true,
                tools: Some(2),
                detail: "2 tool(s)".to_string(),
            }),
        );
        let list = rows.as_ref().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "beta");
        assert_eq!(list[0].status, McpProbeStatus::Unknown);
        assert_eq!(list[0].tools, None);
        assert_eq!(list[0].detail, None);
    }

    #[test]
    fn a_probe_verdict_lands_on_the_row_that_asked_even_after_a_delete_shifts_it() {
        let mut rows = Some(vec![
            row("alpha", McpProbeStatus::Unknown, &[]),
            row("beta", McpProbeStatus::Unknown, &[]),
        ]);
        start_probe(&mut rows, "beta");
        rows.as_mut().unwrap().remove(0); // alpha deleted; beta slides to index 0
        finish_probe(
            &mut rows,
            "beta",
            Ok(ProbeResult {
                ok: false,
                tools: None,
                detail: "401 Unauthorized".to_string(),
            }),
        );
        let list = rows.as_ref().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "beta");
        assert_eq!(list[0].status, McpProbeStatus::Bad);
        assert_eq!(list[0].detail.as_deref(), Some("401 Unauthorized"));
    }

    // -- remove -------------------------------------------------------------

    #[test]
    fn remove_declined_does_nothing() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::with_rows(vec![row("alpha", McpProbeStatus::Ok, &[])]);
        let mut host = FakeHost::new(&[false]);
        let mut rows = Some(vec![row("alpha", McpProbeStatus::Ok, &["KEY"])]);
        remove_one_mcp_server(&mut io, &mut host, "bob", dir, "alpha", &mut rows);
        assert_eq!(host.confirms.len(), 1);
        assert!(io.deleted.is_empty());
        assert_eq!(rows.unwrap().len(), 1);
        assert!(host.notices.is_empty());
        assert_eq!(host.refreshes, 0);
    }

    #[test]
    fn remove_with_secrets_asks_a_second_confirm_and_purges_only_on_yes() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        io.delete = Ok(DeleteResult {
            ok: true,
            purged: vec!["ALPHA_KEY".to_string(), "ALPHA_EXTRA".to_string()],
            error: None,
        });
        let mut host = FakeHost::new(&[true, true]);
        let mut rows = Some(vec![
            row("alpha", McpProbeStatus::Ok, &["ALPHA_KEY", "ALPHA_EXTRA"]),
            row("beta", McpProbeStatus::Ok, &[]),
        ]);
        remove_one_mcp_server(&mut io, &mut host, "bob", dir, "alpha", &mut rows);
        assert_eq!(host.confirms.len(), 2);
        assert_eq!(
            host.confirms[0].title,
            "Remove MCP server 'alpha' from bob?"
        );
        assert!(host.confirms[0].danger);
        assert_eq!(
            host.confirms[1].title,
            "Also delete alpha's 2 vault secret(s)?"
        );
        assert_eq!(
            host.confirms[1].consequence.summary.as_deref(),
            Some("ALPHA_KEY, ALPHA_EXTRA are erased from the vault")
        );
        assert_eq!(io.deleted, vec![("alpha".to_string(), true)]);
        assert_eq!(
            rows.unwrap()
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["beta"]
        );
        assert_eq!(
            host.notices,
            vec!["removed alpha · purged ALPHA_KEY, ALPHA_EXTRA"]
        );
        assert_eq!(host.refreshes, 1);
    }

    #[test]
    fn remove_keeps_the_secrets_when_the_second_confirm_is_declined() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        let mut host = FakeHost::new(&[true, false]);
        let mut rows = Some(vec![row("alpha", McpProbeStatus::Ok, &["ALPHA_KEY"])]);
        remove_one_mcp_server(&mut io, &mut host, "bob", dir, "alpha", &mut rows);
        assert_eq!(io.deleted, vec![("alpha".to_string(), false)]);
        assert_eq!(host.notices, vec!["removed alpha"]);
        assert_eq!(host.refreshes, 1);
    }

    #[test]
    fn remove_without_secrets_never_asks_the_purge_question() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        let mut host = FakeHost::new(&[true]);
        let mut rows = Some(vec![row("alpha", McpProbeStatus::Ok, &[])]);
        remove_one_mcp_server(&mut io, &mut host, "bob", dir, "alpha", &mut rows);
        assert_eq!(host.confirms.len(), 1);
        assert_eq!(io.deleted, vec![("alpha".to_string(), false)]);
        assert_eq!(host.notices, vec!["removed alpha"]);
    }

    #[test]
    fn a_failed_delete_keeps_the_row_and_reports_the_error() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        io.delete = Ok(DeleteResult {
            ok: false,
            purged: Vec::new(),
            error: Some("no such MCP server: 'alpha'".to_string()),
        });
        let mut host = FakeHost::new(&[true]);
        let mut rows = Some(vec![row("alpha", McpProbeStatus::Ok, &[])]);
        remove_one_mcp_server(&mut io, &mut host, "bob", dir, "alpha", &mut rows);
        assert_eq!(rows.unwrap().len(), 1);
        assert_eq!(host.notices, vec!["no such MCP server: 'alpha'"]);
        assert_eq!(host.refreshes, 0);
    }

    #[test]
    fn a_delete_error_falls_back_and_a_rejected_io_reports_the_message() {
        let dir = Path::new("/tmp/persona");
        let mut io = FakeIo::new();
        let mut host = FakeHost::new(&[true]);
        let mut rows = Some(vec![row("alpha", McpProbeStatus::Ok, &[])]);
        io.delete = Ok(DeleteResult {
            ok: false,
            purged: Vec::new(),
            error: None,
        });
        remove_one_mcp_server(&mut io, &mut host, "bob", dir, "alpha", &mut rows);
        assert_eq!(host.notices, vec!["could not remove alpha"]);

        let mut io = FakeIo::new();
        io.delete = Err("disk full".to_string());
        let mut host = FakeHost::new(&[true]);
        remove_one_mcp_server(&mut io, &mut host, "bob", dir, "alpha", &mut rows);
        assert_eq!(host.notices, vec!["could not remove alpha: disk full"]);
        assert_eq!(rows.unwrap().len(), 1);
        assert_eq!(host.refreshes, 0);
    }

    #[test]
    fn the_remove_confirm_states_the_registry_consequence() {
        let request = remove_confirm("bob", "alpha");
        assert_eq!(request.title, "Remove MCP server 'alpha' from bob?");
        assert_eq!(
            request.consequence.summary.as_deref(),
            Some("bob loses every tool this server provides")
        );
        let detail = request.consequence.detail.unwrap();
        assert!(detail.contains("deleted from bob's mcp.json"));
        assert!(detail.contains("phantombot mcp add"));
        assert!(request.danger);
        assert!(!request.consequence.long_running);
        assert!(!request.consequence.restarts);
    }
}
