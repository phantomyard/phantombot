//! Vectors computed by the TypeScript engine (lib/vault.ts, lib/nostrIdentity.ts).

/// `deriveVaultKey(new Uint8Array(32).fill(1))`, hex.
pub const KEY_OF_ONES: &str = "4a5b2f5a896f7fd053c6e6236a0d6ff1ae6bbf22b6cce6adeb3efadb98617e41";

/// `nsecEncode(Uint8Array [1, 2, ..., 32])`.
pub const NSEC_1_TO_32: &str = "nsec1qypqxpq9qcrsszg2pvxq6rs0zqg3yyc5z5tpwxqergd3c8g7rusqpqcc2y";
