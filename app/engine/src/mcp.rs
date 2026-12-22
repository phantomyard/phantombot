//! `phantombot mcp` (src/cli/mcp.ts, R7): the MCP server management tree.
//!
//! Only the help, usage errors and parser are ported here; every action
//! (registry writes, OAuth login, the loopback proxy, the MCP hub) stays on
//! the TypeScript engine until its backend is ported, so each run handler
//! hands over. Behind `PHANTOMYARD_CONTRACT_ROUTE=mcp` until R9.

use crate::cli::{self, ArgDef, ArgKind, CommandDef, Parent, Parsed};
use crate::version;

/// A run the native side declines (the MCP registry, login flow and proxy are
/// not ported yet): the TypeScript engine answers that one.
const HAND_OVER: i32 = i32::MIN;

fn hand_over(_a: &Parsed) -> i32 {
    HAND_OVER
}

const PERSONA_ARG: ArgDef = ArgDef {
    name: "persona",
    kind: ArgKind::String,
    required: false,
    description: "Persona whose registry to use. Defaults to PHANTOMBOT_PERSONA / default persona.",
    default: None,
    alias: None,
};

const ADD_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id (lowercase, e.g. 'github').",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
    ArgDef {
        name: "stdio",
        kind: ArgKind::Boolean,
        required: false,
        description: "Local stdio server.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "http",
        kind: ArgKind::Boolean,
        required: false,
        description: "Remote http server.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "command",
        kind: ArgKind::String,
        required: false,
        description: "stdio: command to spawn (e.g. npx).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "args",
        kind: ArgKind::String,
        required: false,
        description: "stdio: comma-separated argv (e.g. '-y,some-mcp').",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "url",
        kind: ArgKind::String,
        required: false,
        description: "http: the MCP endpoint URL.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "env-secret",
        kind: ArgKind::String,
        required: false,
        description: "env auth: 'VAR' or 'VAR=VAULT_KEY' (repeat via comma). Injects the vault secret into the stdio child.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "value-ref",
        kind: ArgKind::String,
        required: false,
        description: "header auth: vault key holding the bearer token.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "header",
        kind: ArgKind::String,
        required: false,
        description: "header auth: header name (default Authorization).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "header-prefix",
        kind: ArgKind::String,
        required: false,
        description: "header auth: scheme prefix, e.g. 'Bearer '.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "oauth",
        kind: ArgKind::Boolean,
        required: false,
        description: "oauth auth: interactive OAuth 2.1 (finish with `mcp login`).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "token-ref",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: vault key stem for tokens (default derived).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "scopes",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: comma-separated scopes.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "client-file",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: path to a downloaded OAuth-client credentials.json (skip-DCR; e.g. Google). Stored in the vault.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "client-id",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: OAuth client_id supplied directly (alternative to --client-file).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "client-secret",
        kind: ArgKind::String,
        required: false,
        description: "oauth auth: OAuth client_secret (paired with --client-id).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "from-url",
        kind: ArgKind::String,
        required: false,
        description: "Infer transport+auth from a pasted 'Learn More' link and write the registration.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "note",
        kind: ArgKind::String,
        required: false,
        description: "Freeform note (e.g. the setup link).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "dry-run",
        kind: ArgKind::Boolean,
        required: false,
        description: "Print the entry that would be written, don't save.",
        default: None,
        alias: None,
    },
];

const DESCRIBE_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id.",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const STATUS_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: false,
        description: "Server id (omit for all).",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const SEARCH_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "query",
        kind: ArgKind::Positional,
        required: false,
        description: "Keywords (omit to list all).",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const CALL_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "tool",
        kind: ArgKind::Positional,
        required: true,
        description: "Tool name (unqualified).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "args",
        kind: ArgKind::String,
        required: false,
        description: "Tool arguments as a JSON object.",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const LOGIN_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "code",
        kind: ArgKind::String,
        required: false,
        description: "Complete a login with a pasted authorization code.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "redirect-url",
        kind: ArgKind::String,
        required: false,
        description: "The redirect URL printed when the flow began (needed with --code).",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "wait",
        kind: ArgKind::String,
        required: false,
        description: "Milliseconds to hold the loopback listener open for the browser redirect (default 180000; '0' = manual --code path only).",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const REMOVE_ARGS: &[ArgDef] = &[
    ArgDef {
        name: "id",
        kind: ArgKind::Positional,
        required: true,
        description: "Server id.",
        default: None,
        alias: None,
    },
    ArgDef {
        name: "purge",
        kind: ArgKind::Boolean,
        required: false,
        description: "Also delete the server's secrets from the vault.",
        default: None,
        alias: None,
    },
    PERSONA_ARG,
];

const LIST_ARGS: &[ArgDef] = &[PERSONA_ARG];
const PROXY_ARGS: &[ArgDef] = &[PERSONA_ARG];

const HELP: CommandDef = CommandDef {
    name: "help",
    description:
        "Full guide: the three auth methods and the zero-config-file setup flow (for agents).",
    args: &[],
    subcommands: &[],
    run: Some(hand_over),
};

const ADD: CommandDef = CommandDef {
    name: "add",
    description: "Register a server. Use --stdio/--http with an auth method, or --from-url <link> for guided discovery.",
    args: ADD_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const LIST: CommandDef = CommandDef {
    name: "list",
    description: "List registered servers (never prints secret values).",
    args: LIST_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const DESCRIBE: CommandDef = CommandDef {
    name: "describe",
    description: "Show one server's tools + schemas (connects to it).",
    args: DESCRIBE_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const STATUS: CommandDef = CommandDef {
    name: "status",
    description: "Check whether server(s) are reachable + authenticated.",
    args: STATUS_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const SEARCH: CommandDef = CommandDef {
    name: "search",
    description: "Lazy tool discovery across registered servers.",
    args: SEARCH_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const CALL: CommandDef = CommandDef {
    name: "call",
    description: "Invoke a tool on a server.",
    args: CALL_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const LOGIN: CommandDef = CommandDef {
    name: "login",
    description: "Run the OAuth login flow for an oauth-auth server.",
    args: LOGIN_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const REMOVE: CommandDef = CommandDef {
    name: "remove",
    description: "Unregister a server (optionally purge its vault secrets).",
    args: REMOVE_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const PROXY: CommandDef = CommandDef {
    name: "proxy",
    description: "Run the aggregated loopback MCP proxy on stdio (used by MCP-native harnesses).",
    args: PROXY_ARGS,
    subcommands: &[],
    run: Some(hand_over),
};

const MCP: CommandDef = CommandDef {
    name: "mcp",
    description: "Connect this persona to MCP servers; the agent manages them, not a config file.",
    args: &[],
    subcommands: &[
        HELP, ADD, LIST, DESCRIBE, STATUS, SEARCH, CALL, LOGIN, REMOVE, PROXY,
    ],
    run: None,
};

/// `mcp <sub> ...` (without the leading `mcp`). `None` when the action itself
/// must be answered by TypeScript.
pub fn run(args: &[String]) -> Option<i32> {
    let code = cli::run_command(
        &MCP,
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
    fn the_tree_carries_every_mcp_subcommand() {
        let names: Vec<&str> = MCP.subcommands.iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            vec![
                "help", "add", "list", "describe", "status", "search", "call", "login", "remove",
                "proxy"
            ]
        );
    }

    #[test]
    fn add_takes_id_then_persona_then_every_flag() {
        assert_eq!(ADD_ARGS.len(), 20);
        assert_eq!(ADD_ARGS[0].name, "id");
        assert_eq!(ADD_ARGS[0].kind, ArgKind::Positional);
        assert!(ADD_ARGS[0].required);
        assert_eq!(ADD_ARGS[1].name, "persona");
        assert_eq!(ADD_ARGS[19].name, "dry-run");
        assert_eq!(ADD_ARGS[19].kind, ArgKind::Boolean);
    }

    #[test]
    fn positional_requirements_match_the_commands() {
        assert!(DESCRIBE_ARGS[0].required);
        assert!(!STATUS_ARGS[0].required);
        assert!(!SEARCH_ARGS[0].required);
        assert!(CALL_ARGS[0].required && CALL_ARGS[1].required);
        assert!(LOGIN_ARGS[0].required);
        assert!(REMOVE_ARGS[0].required);
    }
}
