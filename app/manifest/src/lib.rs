//! phantomyard-update.json, the Tauri static update manifest one phantombot
//! release carries (see src-tauri/src/update.rs for the feed design).
//!
//! `release.yml` writes the manifest from the signed, renamed assets and
//! re-checks it with `--check`; `promote.yml` checks it again before a release
//! becomes Stable. The TypeScript tool this replaces was
//! `app/scripts/updater-manifest.ts`; the behaviour and the error strings are
//! the same, so the release jobs and their logs stay recognisable.
//!
//! Fail closed: every platform must have its asset and its .sig, or there is
//! no manifest. A partial manifest would silently strand a whole platform.
//!
//!   phantomyard-updater-manifest <version> <assetDir> <sigDir> > phantomyard-update.json
//!   phantomyard-updater-manifest --check <version> <phantomyard-update.json>

use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub const REPO: &str = "phantomyard/phantombot";
/// The manifest's asset name (update.rs MANIFEST_ASSET).
pub const MANIFEST_ASSET: &str = "phantomyard-update.json";

/// Manifest key (update.rs probe_target / the plugin's {os}-{arch}-{bundle})
/// -> asset suffix, in the order the manifest lists them.
pub const PLATFORMS: &[(&str, &str)] = &[
    ("linux-x86_64-deb", "linux-x64.deb"),
    ("linux-x86_64-appimage", "linux-x64.AppImage"),
    ("linux-x86_64-program", "linux-x64"),
    ("darwin-aarch64-app", "macos-arm64.app.tar.gz"),
    ("darwin-x86_64-app", "macos-x64.app.tar.gz"),
    ("windows-x86_64-nsis", "windows-x64.exe"),
    ("windows-aarch64-nsis", "windows-arm64.exe"),
];

/// Not in releases from before the app could live in the user's own folder.
/// Those must stay promotable; promote.yml asks for this entry whenever the
/// release has the file.
const LATER: &str = "linux-x86_64-program";

/// One platform's entry: this release's own asset URL and its minisign
/// signature (base64 of the .sig file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformEntry {
    pub url: String,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub notes: String,
    pub pub_date: String,
    /// Keyed by the update.rs / plugin name; sorted so the file is stable
    /// byte for byte across runs (nothing reads the order).
    pub platforms: BTreeMap<String, PlatformEntry>,
}

pub fn asset_name(version: &str, suffix: &str) -> String {
    format!("phantomyard-v{version}-{suffix}")
}

pub fn asset_url(version: &str, name: &str) -> String {
    format!("https://github.com/{REPO}/releases/download/v{version}/{name}")
}

/// `^\d+\.\d+\.\d+$` — the release tags the feed is keyed on.
fn valid_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// `now.toISOString().replace(/\.\d{3}Z$/, "Z")`: second-precision RFC 3339
/// UTC, e.g. `2026-12-18T12:00:00Z`.
pub fn iso_utc_seconds(now: SystemTime) -> String {
    let secs = match now.duration_since(UNIX_EPOCH) {
        // A time before the epoch has no release to describe; clamp on 0.
        Err(_) => 0,
        Ok(d) => d.as_secs() as i64,
    };
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Days since 1970-01-01 -> (year, month, day), Hinnant's algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Build the manifest for a release. `read_sig(name)` returns the .sig file's
/// text or None; `has_asset(name)` says whether the asset file is there.
/// Anything missing (asset or signature), a non-minisign signature or a
/// malformed version is an error, never a partial manifest.
pub fn build_manifest(
    version: &str,
    read_sig: impl Fn(&str) -> Option<String>,
    has_asset: impl Fn(&str) -> bool,
    now: SystemTime,
) -> Result<Manifest, String> {
    if !valid_version(version) {
        return Err(format!("bad version: {version}"));
    }
    let mut platforms = BTreeMap::new();
    let mut missing: Vec<String> = Vec::new();
    for (key, suffix) in PLATFORMS {
        let name = asset_name(version, suffix);
        let sig = read_sig(&name)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if !has_asset(&name) || sig.is_empty() {
            missing.push(name);
            continue;
        }
        // A .sig is base64 of a minisign signature file; refuse anything
        // else (anything Buffer.from(…, "base64") would decode to garbage).
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(sig.as_bytes())
            .ok()
            .and_then(|b| String::from_utf8(b).ok());
        if !decoded
            .as_deref()
            .is_some_and(|d| d.starts_with("untrusted comment:"))
        {
            return Err(format!("{name}.sig is not a minisign signature"));
        }
        platforms.insert(
            (*key).to_string(),
            PlatformEntry {
                url: asset_url(version, &name),
                signature: sig,
            },
        );
    }
    if !missing.is_empty() {
        return Err(format!(
            "missing asset or signature: {}",
            missing.join(", ")
        ));
    }
    Ok(Manifest {
        version: version.to_string(),
        notes: format!("Phantomyard Desktop {version}"),
        pub_date: iso_utc_seconds(now),
        platforms,
    })
}

/// The promote-time check: the manifest is complete and every URL is this
/// release's own asset. Every problem is returned, so one run reports all.
pub fn check_manifest(version: &str, manifest: &serde_json::Value) -> Vec<String> {
    let serde_json::Value::Object(m) = manifest else {
        return vec!["not an object".to_string()];
    };
    let mut errors: Vec<String> = Vec::new();
    let m_version = match m.get("version") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => "undefined".to_string(),
    };
    if m_version != version {
        errors.push(format!("version {m_version} != {version}"));
    }
    let empty = serde_json::Map::new();
    let platforms = match m.get("platforms") {
        Some(serde_json::Value::Object(p)) => p,
        _ => &empty,
    };
    for (key, suffix) in PLATFORMS {
        let Some(p) = platforms.get(*key) else {
            if *key == LATER {
                continue;
            }
            errors.push(format!("no {key}"));
            continue;
        };
        let Some(p) = p.as_object() else {
            errors.push(format!("no {key}"));
            continue;
        };
        let url = match p.get("url") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => "undefined".to_string(),
        };
        if url != asset_url(version, &asset_name(version, suffix)) {
            errors.push(format!("{key} url {url}"));
        }
        let has_sig =
            matches!(p.get("signature"), Some(serde_json::Value::String(s)) if !s.is_empty());
        if !has_sig {
            errors.push(format!("{key} has no signature"));
        }
    }
    for key in platforms.keys() {
        if !PLATFORMS.iter().any(|(k, _)| k == key) {
            errors.push(format!("unexpected platform {key}"));
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: &str = "1.1.557";

    fn sig() -> String {
        base64::engine::general_purpose::STANDARD
            .encode("untrusted comment: signature from tauri secret key\nRUT...\n")
    }

    fn now() -> SystemTime {
        // 2026-12-18T12:00:00.123Z — the millisecond is dropped, as
        // toISOString().replace() dropped it.
        UNIX_EPOCH + std::time::Duration::from_millis(1_797_595_200_123)
    }

    fn all_names() -> Vec<String> {
        PLATFORMS
            .iter()
            .map(|(_, suffix)| asset_name(V, suffix))
            .collect()
    }

    #[test]
    fn covers_every_shipped_platform_with_this_releases_own_urls() {
        let names = all_names();
        let m =
            build_manifest(V, |_| Some(sig()), |n| names.iter().any(|x| x == n), now()).unwrap();
        let keys: Vec<&String> = m.platforms.keys().collect();
        let mut expected: Vec<String> = PLATFORMS.iter().map(|(k, _)| k.to_string()).collect();
        expected.sort();
        assert_eq!(
            keys.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            expected.iter().map(|s| s.as_str()).collect::<Vec<_>>()
        );
        assert_eq!(
            m.platforms["windows-aarch64-nsis"].url,
            "https://github.com/phantomyard/phantombot/releases/download/v1.1.557/phantomyard-v1.1.557-windows-arm64.exe"
        );
        assert_eq!(m.pub_date, "2026-12-18T12:00:00Z");
        let value = serde_json::to_value(&m).unwrap();
        assert_eq!(check_manifest(V, &value), Vec::<String>::new());
    }

    #[test]
    fn a_release_from_before_the_one_file_program_stays_promotable() {
        let m = build_manifest(V, |_| Some(sig()), |_| true, now()).unwrap();
        assert!(m.platforms[LATER]
            .url
            .ends_with("/phantomyard-v1.1.557-linux-x64"));
        let mut value = serde_json::to_value(&m).unwrap();
        value["platforms"].as_object_mut().unwrap().remove(LATER);
        assert_eq!(check_manifest(V, &value), Vec::<String>::new());
        // A new release cannot be written without it.
        let one_file = asset_name(V, "linux-x64");
        assert!(build_manifest(V, |_| Some(sig()), |n| n != one_file, now()).is_err());
    }

    #[test]
    fn fails_closed_on_a_missing_asset_or_signature() {
        let gone = asset_name(V, "macos-x64.app.tar.gz");
        let names = all_names();
        let missing_asset = build_manifest(
            V,
            |_| Some(sig()),
            |n| names.iter().any(|x| x == n) && n != gone,
            now(),
        )
        .unwrap_err();
        assert!(missing_asset.contains(&gone), "{missing_asset}");
        let missing_sig = build_manifest(
            V,
            |n| if n == gone { None } else { Some(sig()) },
            |n| names.iter().any(|x| x == n),
            now(),
        )
        .unwrap_err();
        assert!(missing_sig.contains(&gone), "{missing_sig}");
    }

    #[test]
    fn refuses_a_non_minisign_signature_and_a_bad_version() {
        let not_minisign =
            build_manifest(V, |_| Some("bm9wZQ==".to_string()), |_| true, now()).unwrap_err();
        assert!(not_minisign.contains("not a minisign"), "{not_minisign}");
        let short = build_manifest("0.1", |_| Some(sig()), |_| true, now()).unwrap_err();
        assert!(short.contains("bad version"), "{short}");
        let prefixed = build_manifest("v1.1.557", |_| Some(sig()), |_| true, now()).unwrap_err();
        assert!(prefixed.contains("bad version"), "{prefixed}");
    }

    #[test]
    fn promote_check_rejects_other_versions_foreign_urls_and_gaps() {
        let names = all_names();
        let m =
            build_manifest(V, |_| Some(sig()), |n| names.iter().any(|x| x == n), now()).unwrap();
        let value = serde_json::to_value(&m).unwrap();

        let other = check_manifest("1.1.558", &value);
        assert!(other[0].contains("version"), "{:?}", other);

        let mut foreign = value.clone();
        foreign["platforms"]["linux-x86_64-deb"]["url"] =
            serde_json::json!("https://evil.example/x.deb");
        assert!(check_manifest(V, &foreign)
            .join(",")
            .contains("linux-x86_64-deb url"));

        let mut gap = value.clone();
        gap["platforms"]
            .as_object_mut()
            .unwrap()
            .remove("darwin-aarch64-app");
        assert_eq!(check_manifest(V, &gap), vec!["no darwin-aarch64-app"]);

        let mut extra = value.clone();
        let entry = extra["platforms"]["linux-x86_64-deb"].clone();
        extra["platforms"]
            .as_object_mut()
            .unwrap()
            .insert("linux-x86_64".to_string(), entry);
        assert_eq!(
            check_manifest(V, &extra),
            vec!["unexpected platform linux-x86_64"]
        );

        assert_eq!(
            check_manifest(V, &serde_json::Value::Null),
            vec!["not an object"]
        );
    }

    #[test]
    fn manifest_keys_are_the_ones_update_rs_and_the_plugin_look_up() {
        // update.rs probe_target + the plugin's {os}-{arch}-{bundle_type} names.
        for (key, _) in PLATFORMS {
            let parts: Vec<&str> = key.split('-').collect();
            assert_eq!(parts.len(), 3, "{key}");
            assert!(matches!(parts[0], "linux" | "darwin" | "windows"), "{key}");
            assert!(matches!(parts[1], "x86_64" | "aarch64"), "{key}");
            assert!(
                matches!(parts[2], "deb" | "appimage" | "program" | "app" | "nsis"),
                "{key}"
            );
        }
    }

    #[test]
    fn iso_time_formats_whole_seconds_in_utc() {
        assert_eq!(
            iso_utc_seconds(UNIX_EPOCH + std::time::Duration::from_secs(0)),
            "1970-01-01T00:00:00Z"
        );
        assert_eq!(
            iso_utc_seconds(UNIX_EPOCH + std::time::Duration::from_secs(1_797_595_200)),
            "2026-12-18T12:00:00Z"
        );
        // A leap day.
        assert_eq!(
            iso_utc_seconds(UNIX_EPOCH + std::time::Duration::from_secs(1_709_164_800)),
            "2024-02-29T00:00:00Z"
        );
    }
}
