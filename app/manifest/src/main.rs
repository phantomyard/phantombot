//! The release's updater-manifest tool. Built and run by release.yml and
//! promote.yml; see src/lib.rs for the rules.

use phantomyard_updater_manifest::{build_manifest, check_manifest, MANIFEST_ASSET};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::SystemTime;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--check") {
        let (Some(version), Some(file)) = (args.get(1), args.get(2)) else {
            eprintln!("usage: {MANIFEST_ASSET} --check <version> <{MANIFEST_ASSET}>");
            return ExitCode::from(2);
        };
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("{file}: {e}");
                return ExitCode::from(1);
            }
        };
        let manifest: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{file}: {e}");
                return ExitCode::from(1);
            }
        };
        let errors = check_manifest(version, &manifest);
        if !errors.is_empty() {
            eprintln!(
                "{file} is not a complete v{version} Phantomyard manifest:\n  {}",
                errors.join("\n  ")
            );
            return ExitCode::from(1);
        }
        eprintln!("{file} ok for v{version}");
        ExitCode::SUCCESS
    } else {
        let (Some(version), Some(asset_dir), Some(sig_dir)) =
            (args.first(), args.get(1), args.get(2))
        else {
            eprintln!("usage: phantomyard-updater-manifest <version> <assetDir> <sigDir>");
            return ExitCode::from(2);
        };
        let asset_dir = Path::new(asset_dir);
        let sig_dir = Path::new(sig_dir);
        let manifest = match build_manifest(
            version,
            |name| {
                let f = sig_dir.join(format!("{name}.sig"));
                std::fs::read_to_string(&f).ok()
            },
            |name| asset_dir.join(name).is_file(),
            SystemTime::now(),
        ) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(1);
            }
        };
        let json = serde_json::to_string_pretty(&manifest).expect("manifest serializes");
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{json}");
        ExitCode::SUCCESS
    }
}
