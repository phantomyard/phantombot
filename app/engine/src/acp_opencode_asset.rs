//! GENERATED — mirrors `src/lib/opencodeProviderAsset.generated.ts`; embeds the
//! OpenCode provider module so the Rust engine can stage it when registering
//! itself with OpenCode (R6 `acp_install_opencode`).
//!
//! The TS asset stores the source base64-encoded (a compiled phantombot binary
//! stamps it to disk). The provider is UTF-8 JavaScript text, so the Rust side
//! embeds it verbatim in `acp_opencode_provider.mjs` and pins the exact bytes
//! with `OPENCODE_PROVIDER_SHA256` — regenerated alongside the TS asset by
//! `scripts/genOpencodeProviderAsset.ts`.

/// `OPENCODE_PROVIDER_FILENAME` — written as this name on disk (OpenCode
/// imports the module by path).
pub const OPENCODE_PROVIDER_FILENAME: &str = "index.mjs";

/// `OPENCODE_PROVIDER_SHA256` — sha256 of the provider source, hex.
pub const OPENCODE_PROVIDER_SHA256: &str =
    "8d9b7d494eaeb0f9920e000200844e1112a2e962659af7744fd4aa218db943ee";

/// The provider module source, verbatim (`OPENCODE_PROVIDER_SOURCE_BASE64`
/// decoded — identical bytes).
pub const OPENCODE_PROVIDER_SOURCE: &str = include_str!("acp_opencode_provider.mjs");
