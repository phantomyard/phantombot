//! The capability-routing Pi extension (`pi-extension/capability-routing/`),
//! embedded so the engine can write it into its managed extensions dir on
//! startup (`pi_extension_provision`). Pi loads it as TypeScript.

/// sha256 over the files sorted by lowercased name: `rel`, NUL, `content`, NUL.
/// It decides whether a host's copy is current. After changing a file, the
/// test in `pi_extension_provision` prints the new value.
pub const PI_EXTENSION_ASSETS_HASH: &str =
    "40add75d42e9981ab4e6b03c051fb763cbe9fc2ac94bbf8c0b765a446cc78800";

/// Relative path -> source text.
pub const PI_EXTENSION_FILES: &[(&str, &str)] = &[
    (
        "index.ts",
        include_str!("../../../../pi-extension/capability-routing/index.ts"),
    ),
    (
        "tools.ts",
        include_str!("../../../../pi-extension/capability-routing/tools.ts"),
    ),
    (
        "spawnPi.ts",
        include_str!("../../../../pi-extension/capability-routing/spawnPi.ts"),
    ),
    (
        "README.md",
        include_str!("../../../../pi-extension/capability-routing/README.md"),
    ),
];
