//! The `phantombot update` backend (R7, app/PLAN.md): download, verify and
//! atomically swap a release binary.
//!
//! The pieces here are the pure/IO half of `src/lib/binaryUpdate.ts` plus
//! the S-last `phantombot` alias hook: every update recreates the permanent
//! alias beside the binary. On top sit the flow (`action.rs`, a port of
//! `runUpdate` in `src/cli/update.ts`) and its production wiring (`host.rs`),
//! which `maintain.rs`'s `update` command runs natively, and the `/update`
//! flow's own production wiring (`notify.rs` core, `flow_host.rs` backends).

pub mod action;
pub mod binary;
pub mod external_updates;
pub mod flow_host;
pub mod host;
pub mod releases;

pub use releases::{
    ambient_github_token_allowed, as_update_channel, default_github_token, detect_supported_arch,
    detect_supported_target, find_latest_release, find_latest_release_with,
    is_phantombot_release_tag, release_asset_name, FindLatestOpts, LatestRelease, ReleaseAsset,
    ReleaseFetch, ReqwestReleaseFetch, UpdateChannel, VaultProvenance, DEFAULT_REPO,
    DEFAULT_UPDATE_CHANNEL, SUPPORTED_TARGETS,
};
pub mod notify;

pub use binary::{
    apply_update, check_writable, cleanup_stale_update_artifacts, current_platform,
    download_and_verify, download_and_verify_with, parse_sha256_sums_line, ApplyOutcome,
    ApplyUpdateOpts, DownloadAndVerifyOpts, DownloadVerified, HttpFetch, ReqwestFetch,
};
pub use external_updates::{
    detect_external_update_manager, detect_external_update_manager_with, external_update_message,
    ExternalUpdateManager,
};
pub use notify::{
    chat_id_number, clear_pending_update, last_notified_path, notify_phantomchat_post_restart,
    pending_update_channel, pending_update_path, read_last_notified, read_pending_update,
    render_post_restart_message, write_last_notified, write_pending_update, PendingUpdate,
    PhantomchatNotifyResult, PhantomchatNotifyStatus, PhantomchatNotifyTransport,
    AUTO_UPDATE_NOTIFY_DELAY_MS,
};
