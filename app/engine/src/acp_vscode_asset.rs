//! GENERATED — mirrors `src/lib/vscodeExtensionAsset.generated.ts`;
//! embeds the first-party VS Code extension .vsix so the Rust engine can stamp
//! it and run `code --install-extension` (R6 `acp_install_vscode`).
//!
//! Regenerated alongside the TS asset by `scripts/genVscodeVsix.ts`: keep the
//! ID, version and filename in sync. The .vsix is a binary zip, so the base64
//! lives in `acp_vscode_asset.b64` and is included at compile time.

/// `VSCODE_EXTENSION_ID`.
pub const VSCODE_EXTENSION_ID: &str = "phantomyard.phantombot-vscode";

/// `VSCODE_EXTENSION_VERSION`.
pub const VSCODE_EXTENSION_VERSION: &str = "0.4.7";

/// `VSCODE_VSIX_FILENAME`.
pub const VSCODE_VSIX_FILENAME: &str = "phantombot-vscode-0.4.7.vsix";

/// `VSCODE_VSIX_BASE64` — the built .vsix, base64-encoded (no trailing newline).
pub const VSCODE_VSIX_BASE64: &str = include_str!("acp_vscode_asset.b64");
