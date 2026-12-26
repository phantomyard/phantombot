//! The OpenCode provider module, embedded so the engine can write it to disk
//! when it registers itself with OpenCode (`acp_install_opencode`). OpenCode
//! loads it as JavaScript. The source is `acp_opencode_provider.mjs`, its tests
//! are in `editors/opencode/tests`.

/// The name it is written as (OpenCode imports the module by path).
pub const OPENCODE_PROVIDER_FILENAME: &str = "index.mjs";

/// sha256 of the source, hex. After changing it, the test in
/// `acp_install_opencode` prints the new value.
pub const OPENCODE_PROVIDER_SHA256: &str =
    "8d9b7d494eaeb0f9920e000200844e1112a2e962659af7744fd4aa218db943ee";

/// The module source, verbatim.
pub const OPENCODE_PROVIDER_SOURCE: &str = include_str!("acp_opencode_provider.mjs");
