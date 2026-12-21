//! R3 turn engine (#861): the harness contract, the chain, and (later in R3)
//! the orchestrator that runs a turn through them. Ported from
//! src/harnesses/{types,payload,buildChain}.ts and src/lib/harnessReconcile.ts.

pub mod alert;
pub mod chain;
pub mod harness;
pub mod killer;
pub mod payload;
pub mod replay;
pub mod runner;
pub mod tool_note;
