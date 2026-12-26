//! `phantombot p2p` (src/cli/p2p.ts, R7): the P2P WebRTC transport command
//! tree.
//!
//! Help, usage errors and parser, then the `status` action itself: it reads
//! `config.toml` through the R1 loader and prints the resolved P2P transport
//! settings (`config.p2p ?? DEFAULT_P2P`), exactly like the TypeScript
//! command. Behind `PHANTOMYARD_CONTRACT_ROUTE=p2p` until R9.
//!
//! [`node`] is the transport itself, one per PhantomChat persona.

pub mod node;
mod peer;
mod signaling;

use serde_json::Value;

use crate::cli::{self, CommandDef, Parent, Parsed};
use crate::version;

/// `DEFAULT_P2P` (src/config.ts): enabled, Google's public STUN.
const DEFAULT_STUN: [&str; 2] = [
    "stun:stun.l.google.com:19302",
    "stun:stun1.l.google.com:19302",
];

/// The resolved `P2PSettings` — `enabled` and `stunServers`, with the TS
/// defaults when the config has no `[p2p]` table.
pub(crate) fn resolved_p2p(p2p: Option<&Value>) -> (bool, Vec<String>) {
    let enabled = p2p
        .and_then(|v| v.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let stun = p2p
        .and_then(|v| v.get("stunServers"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| DEFAULT_STUN.iter().map(|s| s.to_string()).collect());
    (enabled, stun)
}

/// The full `p2p status` text (src/cli/p2p.ts) for a resolved config.
fn status_text(p2p: Option<&Value>) -> String {
    let (enabled, stun) = resolved_p2p(p2p);
    let mut out = String::new();
    out.push_str("P2P WebRTC transport (phantombot#258, #61)\n");
    out.push_str(&format!(
        "  enabled:  {}\n",
        if enabled { "yes" } else { "no (relay-only)" }
    ));
    out.push_str(&format!(
        "  STUN:     {}\n",
        if stun.is_empty() {
            "none (host candidates only)".to_string()
        } else {
            stun.join(", ")
        }
    ));
    if enabled {
        out.push_str(
            "\n  Peers connect on demand over WebRTC (STUN-traversed) with a Nostr \
             relay fallback. Live peer state appears in the `phantombot run` logs \
             (`[p2p] peer …`).\n",
        );
    } else {
        out.push_str(
            "\nP2P is disabled. Enable it with `p2p.enabled = true` in config.toml \
             (or PHANTOMBOT_P2P_ENABLED=1), then restart the service.\n",
        );
    }
    out
}

/// `phantombot p2p status`: load the config and print the resolved settings.
fn status_run(_a: &Parsed) -> i32 {
    match crate::config::load(None) {
        Ok(config) => {
            print!("{}", status_text(config.p2p.as_ref()));
            0
        }
        Err(e) => {
            eprintln!("phantombot p2p status: {e}");
            1
        }
    }
}

const STATUS: CommandDef = CommandDef {
    name: "status",
    description: "Show P2P transport config and whether a local node is listening.",
    args: &[],
    subcommands: &[],
    run: Some(status_run),
};

const STATUS_SUBCOMMANDS: &[CommandDef] = &[STATUS];

pub(crate) const P2P: CommandDef = CommandDef {
    name: "p2p",
    description: "Run the relay-free P2P transport node used by PhantomChat.",
    args: &[],
    subcommands: STATUS_SUBCOMMANDS,
    run: None,
};

/// `p2p` (the command name, then its arguments).
pub fn run(args: &[String]) -> Option<i32> {
    Some(cli::run_command(
        &P2P,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn p2p_has_the_status_subcommand() {
        assert_eq!(P2P.name, "p2p");
        assert_eq!(P2P.subcommands.len(), 1);
        assert_eq!(STATUS.name, "status");
        assert!(STATUS.args.is_empty());
        assert!(STATUS.run.is_some());
    }

    #[test]
    fn status_text_matches_the_typescript_output_when_enabled() {
        let p2p = json!({
            "enabled": true,
            "stunServers": ["stun:stun.l.google.com:19302", "stun:stun1.l.google.com:19302"]
        });
        assert_eq!(
            status_text(Some(&p2p)),
            "P2P WebRTC transport (phantombot#258, #61)\n  enabled:  yes\n  STUN:     stun:stun.l.google.com:19302, stun:stun1.l.google.com:19302\n\n  Peers connect on demand over WebRTC (STUN-traversed) with a Nostr relay fallback. Live peer state appears in the `phantombot run` logs (`[p2p] peer …`).\n"
        );
    }

    #[test]
    fn status_text_handles_disabled_and_empty_stun() {
        let p2p = json!({ "enabled": false, "stunServers": [] });
        assert_eq!(
            status_text(Some(&p2p)),
            "P2P WebRTC transport (phantombot#258, #61)\n  enabled:  no (relay-only)\n  STUN:     none (host candidates only)\n\nP2P is disabled. Enable it with `p2p.enabled = true` in config.toml (or PHANTOMBOT_P2P_ENABLED=1), then restart the service.\n"
        );
    }

    #[test]
    fn status_text_falls_back_to_default_p2p() {
        let (enabled, stun) = resolved_p2p(None);
        assert!(enabled);
        assert_eq!(stun, DEFAULT_STUN);
        assert_eq!(status_text(None), status_text(Some(&json!({}))));
    }
}
