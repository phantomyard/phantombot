//! `app/src-tauri/src/api.js` — the JavaScript the app injects into the
//! PhantomChat webview — ported from `app/src-tauri/src/api.test.ts` and
//! `app/src-tauri/src/api-glue.test.ts`.
//!
//! api.js stays JavaScript (it runs inside the page, before the page's own
//! scripts), so there is no Rust type to call it through. Each guard runs the
//! real file under `node` and fails on the harness's exit status; the
//! harnesses are `tests/js/*.mjs`. `node` is on every GitHub runner and on
//! the Linux desktops this suite targets; a missing `node` fails loudly here
//! rather than silently skipping the guard.
//!
//!   - `api_notification.mjs`: the macOS Notification shim, driven the way
//!     PhantomChat's uiNotificationsManager drives it.
//!   - `api_glue.mjs`: the in-app permission pre-flight around
//!     getUserMedia/getDisplayMedia and the Linux paste fallback.
//!
//! The harnesses need `node`, which is on the GitHub runners and the Linux boxes
//! this suite targets but is not a Windows developer prerequisite; gate to unix so
//! `cargo test --workspace` on Windows compiles and the app-core job still runs it.
#![cfg(unix)]

use phantomyard_guards::repo_root;
use std::process::Command;

fn run_harness(harness: &str) {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = manifest.join("tests").join("js").join(harness);
    let api_js = repo_root().join("app/src-tauri/src/api.js");
    let out = Command::new("node")
        .arg(&script)
        .arg(&api_js)
        .output()
        .unwrap_or_else(|e| {
            panic!("could not run node for {harness} (the api.js guard needs node on PATH): {e}")
        });
    assert!(
        out.status.success(),
        "{harness} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn macos_notification_shim() {
    run_harness("api_notification.mjs");
}

#[test]
fn permission_preflight_and_linux_paste_fallback() {
    run_harness("api_glue.mjs");
}
