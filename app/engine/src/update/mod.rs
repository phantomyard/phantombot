//! The `phantombot update` backend (R7, app/PLAN.md): download, verify and
//! atomically swap a release binary.
//!
//! The pieces here are the pure/IO half of `src/lib/binaryUpdate.ts` plus
//! the S-last `phantombot` alias hook: every update recreates the permanent
//! alias beside the binary. The command tree and the interactive flow
//! (`src/cli/update.ts`) sit on top once the remaining R7 backends land;
//! meanwhile this module is unrouted and judged by its own unit tests.

pub mod action;
pub mod binary;
pub mod external_updates;

pub use binary::{
    apply_update, check_writable, cleanup_stale_update_artifacts, current_platform,
    download_and_verify, download_and_verify_with, parse_sha256_sums_line, ApplyOutcome,
    ApplyUpdateOpts, DownloadAndVerifyOpts, DownloadVerified, HttpFetch, ReqwestFetch,
};
pub use external_updates::{
    detect_external_update_manager, detect_external_update_manager_with, external_update_message,
    ExternalUpdateManager,
};
