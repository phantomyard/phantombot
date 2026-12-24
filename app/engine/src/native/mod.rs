//! The `native` harness's own engine: the brain that ships in this binary and
//! needs only a provider key. It replaces the embedded pi.
//!
//! The tools here answer a model in pi's exact wording, so a prompt written
//! for the pi-based engine keeps working.

pub mod agent;
pub mod cli;
pub mod context;
pub mod edit;
pub mod files;
pub mod http;
pub mod image;
pub mod local;
mod output;
pub mod paths;
pub mod provider;
pub mod search;
pub mod shell;
pub mod tools;
pub mod truncate;
