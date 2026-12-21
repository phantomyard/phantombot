//! The phantombot engine in Rust, one area per PR (app/PLAN.md, S2+).
//!
//! `phantomyard-ai` asks [`run_native`] first; a command it does not take
//! (not ported yet, or a form only the TypeScript parser handles) goes to the
//! built-in phantombot engine as before. A ported area only takes over once
//! the contract tests in tests/contract/ pass against it on every build.
//!
//! Ported so far: `workspace lock|unlock|status` (S2), `vault
//! list|get|set|unset|exec` (S3), `memory search` (S3 memory, D), `task list|show|log` (tasks, T1).
//!
//! `PHANTOMYARD_NATIVE=0` (or off/false/no) sends everything to the
//! TypeScript engine, for comparing the two or backing out of a port.

pub mod config;
pub mod js;
pub mod liveness;
pub mod localtime;
pub mod log;
pub mod memdb;
pub mod memory;
pub mod paths;
pub mod persona;
pub mod registry;
pub mod tasks;
pub mod vault;
pub mod workspace;
pub mod workspace_lock;

/// Runs `args` (phantombot's argv without the program name) natively and
/// returns the exit code, or `None` when the engine should run it.
pub fn run_native(args: &[String]) -> Option<i32> {
    if !native_enabled() {
        return None;
    }
    let (command, rest) = args.split_first()?;
    match command.as_str() {
        "workspace" => workspace::run(rest),
        "vault" => vault::run(rest),
        "memory" => memory::run(rest),
        "task" => tasks::run(rest),
        _ => None,
    }
}

pub fn native_enabled() -> bool {
    js::toggle("PHANTOMYARD_NATIVE", true)
}

/// The contract runner's gate for R1-R8 areas (app/PLAN.md): those areas are
/// not routed before R9, so the packaged app runs their Rust code only when
/// the runner sets `PHANTOMYARD_CONTRACT_ROUTE=<area>`.
pub fn contract_route(area: &str) -> bool {
    std::env::var("PHANTOMYARD_CONTRACT_ROUTE")
        .map(|v| v == area)
        .unwrap_or(false)
}
