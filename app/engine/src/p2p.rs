//! `phantombot p2p` (src/cli/p2p.ts, R7): the P2P WebRTC transport command
//! tree.
//!
//! Only the help, usage errors and parser are ported here; the action itself
//! (reading config.toml and printing the resolved P2P settings) stays on the
//! TypeScript engine until its backend is ported, so the run handler hands
//! over. Behind `PHANTOMYARD_CONTRACT_ROUTE=p2p` until R9.

use crate::cli::{self, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (the config loader is not ported yet): the
/// TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const STATUS: CommandDef = CommandDef {
    name: "status",
    description: "Show P2P transport config and whether a local node is listening.",
    args: &[],
    subcommands: &[],
    run: Some(hand_over),
};

const STATUS_SUBCOMMANDS: &[CommandDef] = &[STATUS];

const P2P: CommandDef = CommandDef {
    name: "p2p",
    description: "Run the relay-free P2P transport node used by PhantomChat.",
    args: &[],
    subcommands: STATUS_SUBCOMMANDS,
    run: None,
};

/// `p2p` (the command name, then its arguments). `None` when the action
/// itself must be answered by TypeScript.
pub fn run(args: &[String]) -> Option<i32> {
    let code = cli::run_command(
        &P2P,
        args,
        Some(Parent {
            name: "phantombot",
            version: Some(version::VERSION),
        }),
    );
    if code == HAND_OVER {
        None
    } else {
        Some(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p2p_has_the_status_subcommand() {
        assert_eq!(P2P.name, "p2p");
        assert_eq!(P2P.subcommands.len(), 1);
        assert_eq!(STATUS.name, "status");
        assert!(STATUS.args.is_empty());
    }
}
