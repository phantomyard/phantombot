//! R3 turn engine (#861): the harness contract, the chain, and (later in R3)
//! the orchestrator that runs a turn through them. Ported from
//! src/harnesses/{types,payload,buildChain}.ts and src/lib/harnessReconcile.ts.

pub mod alert;
pub mod argv_files;
pub mod audit_log;
pub mod body_guard;
pub mod chain;
pub mod chain_complete;
pub mod claude;
pub mod coder_swap;
pub mod codex;
pub mod cooldown;
pub mod cooldown_persist;
pub mod decision_model;
pub mod decision_model_health;
pub mod decision_model_judge;
pub mod decision_model_router;
pub mod durable_facts;
pub mod env;
pub mod fallback;
pub mod harness;
pub mod harness_failure_log;
pub mod hold_notify_window;
pub mod hold_relay;
pub mod killer;
pub mod native_agent_dir;
pub mod nightly;
pub mod nightly_commitment_review;
pub mod nightly_compact;
pub mod nightly_driver;
pub mod orchestrator;
pub mod payload;
pub mod pi;
pub mod proc;
pub mod prompt_cache;
pub mod prompt_safe;
pub mod recovery;
pub mod replay;
pub mod resume;
pub mod runner;
pub mod scratch;
pub mod screen;
pub mod soft_deadline;
pub mod threat_judge;
pub mod tool_note;
pub mod turn_digest;
