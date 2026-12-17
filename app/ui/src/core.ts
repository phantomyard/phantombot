// The ONLY module that talks to the Rust core. Components import from here,
// never from @tauri-apps/api directly, so the Phase 5 PWA can swap this file
// for the wasm core without touching a component.
//
// Phase 0 replaces these hand-written types with ones generated from Rust
// (specta). Until then they must mirror phantomyard-core exactly.
import { invoke } from "@tauri-apps/api/core";

export interface AppInfo {
  name: string;
  binary: string;
  version: string;
}

export function appInfo(): Promise<AppInfo> {
  return invoke<AppInfo>("app_info");
}
