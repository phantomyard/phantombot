//! GitHub Releases discovery client (`src/lib/githubReleases.ts`, R7).
//!
//! Used by `phantombot update` to discover the latest released version and the
//! right binary asset for the host arch. No GitHub auth is needed because the
//! repo is public; if the API rate-limits us (60/h unauth) the active persona's
//! `GITHUB_TOKEN` is honoured for higher caps (vault first, guarded ambient env
//! fallback). If the token is rejected (401) or rate-limited (403) — e.g. a
//! GitHub App installation token scoped to a different org — we transparently
//! retry once without the auth header before failing.
//!
//! Repo coordinates are env-overridable (`PHANTOMBOT_UPDATE_REPO=owner/name`)
//! so a future repo move can be staged through env without a rebuild.
//!
//! Two release rings: `stable` resolves `/releases/latest` (which excludes
//! prereleases by design), `preview` resolves the `/releases` LIST newest-first
//! and takes its first non-draft entry. A release feed can also carry
//! `app-v*` desktop-app releases and `app-feed-*` pointer releases; only tags
//! matching `vMAJOR.MINOR.PATCH` are phantombot engine releases.

use std::path::{Path, PathBuf};

use serde_json::Value;

pub const DEFAULT_REPO: &str = "phantomyard/phantombot";

/// How many releases to pull when resolving the preview ring. Just headroom
/// for a run of drafts — not a page we walk.
const PREVIEW_PAGE_SIZE: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateChannel {
    Stable,
    Preview,
}

impl UpdateChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Preview => "preview",
        }
    }
}

/// Ring a host follows when nothing says otherwise. Fail-closed: stable.
pub const DEFAULT_UPDATE_CHANNEL: UpdateChannel = UpdateChannel::Stable;

/// `asUpdateChannel`: narrow an arbitrary value (TOML key, env var, JSON) to
/// an `UpdateChannel`. Anything else is `None` so callers can warn + fall
/// back rather than silently following a ring the operator did not ask for.
pub fn as_update_channel(v: &Value) -> Option<UpdateChannel> {
    match v.as_str() {
        Some("stable") => Some(UpdateChannel::Stable),
        Some("preview") => Some(UpdateChannel::Preview),
        _ => None,
    }
}

/// The shape of a phantombot engine release tag: `v` + three numeric parts,
/// exactly what release.yml cuts (`v1.1.537`). `app-v*` desktop releases and
/// `app-feed-*` pointer releases share this feed and must be skipped.
pub fn is_phantombot_release_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let mut parts = rest.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [major, minor, patch]
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// True when the JSON value is a string naming a phantombot engine release.
pub fn is_phantombot_release_value(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(is_phantombot_release_tag)
}

/// The targets the release workflow actually builds, in the resolver's order.
pub const SUPPORTED_TARGETS: [&str; 6] = [
    "linux-x64",
    "linux-arm64",
    "darwin-x64",
    "darwin-arm64",
    "windows-x64",
    "windows-arm64",
];

/// Map an arch to the suffix the release workflow uses. `None` for anything we
/// don't ship binaries for.
pub fn detect_supported_arch(proc_arch: &str) -> Option<&'static str> {
    match proc_arch {
        "x64" => Some("x64"),
        "arm64" => Some("arm64"),
        _ => None,
    }
}

/// Map (platform, arch) to one of the release-target tuples we ship. `None`
/// for combinations the workflow doesn't build (e.g. linux-ia32).
pub fn detect_supported_target(proc_platform: &str, proc_arch: &str) -> Option<&'static str> {
    let arch = detect_supported_arch(proc_arch)?;
    match proc_platform {
        "linux" => Some(if arch == "x64" {
            "linux-x64"
        } else {
            "linux-arm64"
        }),
        "darwin" => Some(if arch == "x64" {
            "darwin-x64"
        } else {
            "darwin-arm64"
        }),
        "win32" => Some(if arch == "x64" {
            "windows-x64"
        } else {
            "windows-arm64"
        }),
        _ => None,
    }
}

/// The desktop app as one bare file, for its copy in the user's own folder.
/// Never what the engine-only build asks for, nor the other way round.
pub const DESKTOP_LINUX_TARGET: &str = "desktop-linux-x64";

/// The release asset filename for a (tag, target). Windows binaries carry a
/// `.exe` suffix (that's how the release workflow uploads them).
pub fn release_asset_name(tag: &str, target: &str) -> String {
    if target == DESKTOP_LINUX_TARGET {
        return format!("phantomyard-{tag}-linux-x64");
    }
    let base = format!("phantombot-{tag}-{target}");
    if target.starts_with("windows-") {
        format!("{base}.exe")
    } else {
        base
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestRelease {
    /// Without the leading `v`, e.g. "1.0.43".
    pub version: String,
    /// The full tag, e.g. "v1.0.43".
    pub tag: String,
    /// ISO timestamp GitHub published the release.
    pub published_at: Option<String>,
    /// GitHub release notes. May be empty.
    pub body: String,
    /// The binary asset for the requested target.
    pub binary: ReleaseAsset,
    /// The SHA256SUMS file alongside it.
    pub checksums: ReleaseAsset,
    /// True when GitHub has this release flagged as a prerelease.
    pub prerelease: bool,
}

/// HTTP GET used by [`find_latest_release_with`]. `Ok((status, body))` is any
/// completed exchange; `Err` is a transport failure. Tests inject a mock;
/// production uses [`ReqwestReleaseFetch`].
pub trait ReleaseFetch {
    fn get(&self, url: &str, headers: &[(String, String)]) -> Result<(u16, String), String>;
}

/// The real fetcher: reqwest on a current-thread runtime, the same TLS stack
/// the rest of the engine uses.
pub struct ReqwestReleaseFetch;

impl ReleaseFetch for ReqwestReleaseFetch {
    fn get(&self, url: &str, headers: &[(String, String)]) -> Result<(u16, String), String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async {
            // GitHub rejects UA-less requests with 403; set one explicitly
            // (`build_headers` keeps its parity shape, so the client carries it).
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .user_agent(format!("phantombot/{}", crate::version::VERSION))
                .build()
                .map_err(|e| e.to_string())?;
            let mut req = client.get(url);
            for (k, v) in headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let res = req.send().await.map_err(|e| e.to_string())?;
            let status = res.status().as_u16();
            let text = res.text().await.map_err(|e| e.to_string())?;
            Ok((status, text))
        })
    }
}

#[derive(Debug, Clone)]
pub struct FindLatestOpts<'a> {
    pub target: &'a str,
    pub channel: UpdateChannel,
    /// Override the upstream repo. Default: env var or [`DEFAULT_REPO`].
    pub repo: Option<&'a str>,
}

impl<'a> FindLatestOpts<'a> {
    pub fn new(target: &'a str) -> Self {
        Self {
            target,
            channel: DEFAULT_UPDATE_CHANNEL,
            repo: None,
        }
    }
}

fn build_headers(with_auth: bool, token: Option<&str>) -> Vec<(String, String)> {
    let mut headers = vec![
        (
            "accept".to_string(),
            "application/vnd.github+json".to_string(),
        ),
        ("x-github-api-version".to_string(), "2022-11-28".to_string()),
    ];
    if let Some(t) = token.filter(|_| with_auth) {
        headers.push(("authorization".to_string(), format!("Bearer {t}")));
    }
    headers
}

fn resolve_repo(opts: &FindLatestOpts) -> String {
    if let Some(repo) = opts.repo {
        return repo.to_string();
    }
    match std::env::var("PHANTOMBOT_UPDATE_REPO") {
        Ok(v) => v,
        Err(_) => DEFAULT_REPO.to_string(),
    }
}

/// Resolve the newest release on the requested ring, find the binary asset
/// that matches the requested target + the SHA256SUMS file beside it, and
/// return everything `phantombot update` needs to download and verify.
///
/// Resolves the active persona's `GITHUB_TOKEN` from its vault, falling back
/// to the ambient env only when `provenance` says the value may stand in
/// (`getPersonaSecret` / `ambientEnvKeyAllowed`). See
/// [`find_latest_release_with`] to inject a token.
pub fn find_latest_release(
    opts: &FindLatestOpts,
    fetch: &dyn ReleaseFetch,
    provenance: VaultProvenance,
) -> Result<LatestRelease, String> {
    let token = default_github_token(provenance);
    find_latest_release_with(opts, fetch, token.as_deref())
}

/// [`find_latest_release`] with the fetcher and token injected (tests).
pub fn find_latest_release_with(
    opts: &FindLatestOpts,
    fetch: &dyn ReleaseFetch,
    token: Option<&str>,
) -> Result<LatestRelease, String> {
    let channel = opts.channel;
    let repo = resolve_repo(opts);
    // Preview asks for the LIST (newest first, prereleases included); stable
    // asks for the single endpoint that filters prereleases out for us.
    let url = match channel {
        UpdateChannel::Preview => {
            format!("https://api.github.com/repos/{repo}/releases?per_page={PREVIEW_PAGE_SIZE}")
        }
        UpdateChannel::Stable => format!("https://api.github.com/repos/{repo}/releases/latest"),
    };

    let had_token = token.is_some();
    let mut res = match fetch.get(&url, &build_headers(had_token, token)) {
        Ok(r) => r,
        Err(e) => return Err(format!("network error reaching {url}: {e}")),
    };

    // GitHub App installation tokens are scoped to a single org's repos. Using
    // one against a public repo outside that org returns 401 — the token is
    // "valid" but not authorized for this resource. The release endpoint is
    // public, so an unauthenticated retry usually succeeds. We also retry on
    // 403 in case the token itself is rate-limited or suspended while the
    // unauth pool still has budget. See issue #115.
    let mut retried_unauth = false;
    if had_token && (res.0 == 401 || res.0 == 403) {
        if let Ok(retry) = fetch.get(&url, &build_headers(false, None)) {
            res = retry;
            retried_unauth = true;
        }
    }

    let (status, text) = res;
    if status == 403 {
        return Err(if retried_unauth {
            "GitHub API rate-limited (60/h) even after retrying without GITHUB_TOKEN. Try again later.".to_string()
        } else {
            "GitHub API rate-limited (60/h unauth). Set GITHUB_TOKEN in env to lift the cap."
                .to_string()
        });
    }
    if status == 401 {
        return Err(if retried_unauth {
            format!("GitHub API HTTP 401 from {url} (unauth retry also rejected — unexpected for a public repo)")
        } else {
            format!("GitHub API HTTP 401 from {url} (token rejected; is GITHUB_TOKEN scoped to a different org?)")
        });
    }
    if status == 404 {
        return Err(format!(
            "no releases found at {repo}. Has the workflow ever produced one?"
        ));
    }
    if !(200..300).contains(&status) {
        return Err(format!("GitHub API HTTP {status} from {url}"));
    }

    let payload: Value = if text.is_empty() {
        // `Response.json()` reports an empty body differently from `JSON.parse`.
        return Err("GitHub API returned non-JSON: Unexpected end of JSON input".to_string());
    } else {
        crate::js_json::json_parse(&text)
            .map_err(|e| format!("GitHub API returned non-JSON: {e}"))?
    };

    // Preview: pick the newest non-draft PHANTOMBOT entry off the list. A
    // DRAFT has no public assets and no tag on the repo, so installing one is
    // impossible — skip past it rather than failing the whole check. A
    // non-phantombot tag (an `app-v*` desktop-app release) is skipped the same
    // way: it shares this feed but is not ours to install. Prereleases are
    // exactly what we are here for, so they are NOT skipped.
    let body: &Value = match channel {
        UpdateChannel::Preview => {
            let Value::Array(list) = &payload else {
                return Err(format!(
                    "GitHub API returned a non-array release list from {url}"
                ));
            };
            let candidate = list.iter().find(|r| {
                r.is_object()
                    && r.get("draft").and_then(Value::as_bool) != Some(true)
                    && is_phantombot_release_value(r.get("tag_name"))
            });
            let Some(candidate) = candidate else {
                return Err(if list.is_empty() {
                    format!("no releases found at {repo}. Has the workflow ever produced one?")
                } else {
                    format!(
                        "none of the newest {} release(s) at {repo} is a published phantombot release (all drafts or other tags)",
                        list.len()
                    )
                });
            };
            candidate
        }
        UpdateChannel::Stable => {
            // Stable trusts GitHub's "latest" pointer, which promote.yml sets
            // and which may legitimately point BACKWARDS after a rollback — so
            // we must not second-guess it by walking the list. But if that
            // pointer ever lands on a non-phantombot release (an app release
            // published without `--latest=false`), fail closed: stay on the
            // current binary and say why.
            if let Some(tag) = payload.get("tag_name").and_then(Value::as_str) {
                if !is_phantombot_release_tag(tag) {
                    return Err(format!(
                        "the latest release at {repo} is {tag}, not a phantombot release; staying put. Re-run promote.yml to point \"latest\" back at a phantombot tag"
                    ));
                }
            }
            &payload
        }
    };

    let Some(tag) = body.get("tag_name").and_then(Value::as_str) else {
        return Err("GitHub API response missing tag_name or assets".to_string());
    };
    let Some(assets) = body.get("assets").and_then(Value::as_array) else {
        return Err("GitHub API response missing tag_name or assets".to_string());
    };

    let version = tag.strip_prefix('v').unwrap_or(tag).to_string();
    let wanted_binary_name = release_asset_name(tag, opts.target);
    let find_asset = |name: &str| {
        assets
            .iter()
            .find(|a| a.get("name").and_then(Value::as_str) == Some(name))
    };
    let to_asset = |a: &Value| ReleaseAsset {
        name: a
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        url: a
            .get("browser_download_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        size: a.get("size").and_then(Value::as_i64).unwrap_or(0),
    };

    let Some(binary) = find_asset(&wanted_binary_name) else {
        let have: Vec<&str> = assets
            .iter()
            .map(|a| a.get("name").and_then(Value::as_str).unwrap_or(""))
            .collect();
        // `have || "(none)"`: an empty list AND a list of blank names both
        // render "(none)".
        let have = have.join(", ");
        let have = if have.is_empty() {
            "(none)".to_string()
        } else {
            have
        };
        return Err(format!(
            "release {tag} has no asset named {wanted_binary_name} (have: {have})"
        ));
    };
    let Some(checksums) = find_asset("SHA256SUMS") else {
        return Err(format!(
            "release {tag} has no SHA256SUMS asset; refusing to install without checksum verification"
        ));
    };

    let published_at = body
        .get("published_at")
        .and_then(Value::as_str)
        .map(str::to_string);
    let body_text = body
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let prerelease = body.get("prerelease").and_then(Value::as_bool) == Some(true);

    Ok(LatestRelease {
        version,
        tag: tag.to_string(),
        published_at,
        body: body_text,
        binary: to_asset(binary),
        checksums: to_asset(checksums),
        prerelease,
    })
}

/// Which vault secrets THIS process injected into its env, and whether the
/// last injection was the persona whose secret is being resolved. Mirrors the
/// `TickInput` provenance (`vault_tracked` / `vault_loaded_persona_dir`) and
/// `vaultEnvTracking.ts`: an ambient `GITHUB_TOKEN` may stand in only when it
/// was NOT injected from a vault, or was injected from this same persona.
#[derive(Debug, Clone, Copy, Default)]
pub struct VaultProvenance<'a> {
    pub vault_tracked: &'a [String],
    pub vault_loaded_persona_dir: bool,
}

/// May the ambient `GITHUB_TOKEN` stand in for missing vault rows?
/// `ambientEnvKeyAllowed(config, "GITHUB_TOKEN", persona)`.
pub fn ambient_github_token_allowed(provenance: VaultProvenance) -> bool {
    let injected = provenance.vault_tracked.iter().any(|k| k == "GITHUB_TOKEN");
    !injected || provenance.vault_loaded_persona_dir
}

/// Resolve release auth like every other internal secret: the active persona's
/// vault first, then a host-wide ambient value (`process.env`) only when
/// [`ambient_github_token_allowed`] passes. A vault failure degrades to the
/// public unauthenticated API rather than blocking an update check.
///
/// `config::load` is not ported yet (R1), so the persona dir is resolved the
/// same way `loadConfig` resolves it from env/state/global config.toml.
pub fn default_github_token(provenance: VaultProvenance) -> Option<String> {
    if let Some(dir) = default_persona_dir() {
        if let Some(secret) = read_persona_secret(&dir, "GITHUB_TOKEN") {
            return Some(secret);
        }
    }
    if !ambient_github_token_allowed(provenance) {
        return None;
    }
    std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|v: &String| !v.is_empty())
}

/// The persona whose vault this process would have loaded (`loadConfig()`'s
/// default persona): env, then state.json, then global config.toml, then
/// `phantom`; personas dir from env, global config.toml, then XDG data home.
fn default_persona_dir() -> Option<PathBuf> {
    let config_path = crate::paths::host_location("PHANTOMBOT_CONFIG", || {
        crate::paths::xdg_config_home()
            .join("phantombot")
            .join("config.toml")
    });
    let data_home = crate::paths::xdg_data_home();
    let state_path = crate::paths::host_location("PHANTOMBOT_STATE", || {
        data_home.join("phantombot").join("state.json")
    });
    let state_default = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            v.get("default_persona")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let global = std::fs::read_to_string(&config_path)
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok());

    let persona = match std::env::var("PHANTOMBOT_DEFAULT_PERSONA") {
        Ok(v) => v,
        Err(_) => state_default
            .or_else(|| {
                global
                    .as_ref()
                    .and_then(|g| g.get("default_persona"))
                    .and_then(toml::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "phantom".to_string()),
    };
    let personas_dir = match std::env::var_os("PHANTOMBOT_PERSONAS_DIR") {
        Some(v) => PathBuf::from(v),
        None => global
            .as_ref()
            .and_then(|g| g.get("personas_dir"))
            .and_then(toml::Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| data_home.join("phantombot").join("personas")),
    };
    Some(personas_dir.join(persona))
}

/// `getPersonaSecretStrict`: read the persona's own vault row, opening an
/// EXISTING vault only. Never throws.
fn read_persona_secret(persona_dir: &Path, name: &str) -> Option<String> {
    if !crate::vault::store::vault_path(persona_dir).is_file() {
        return None;
    }
    let vault = crate::vault::resolve::open(persona_dir)?;
    match vault.get(name) {
        Ok(Some(Ok(value))) if !value.is_empty() => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    /// Mock fetcher: replies vary by whether an `authorization` header is set,
    /// and every call records the URL + whether auth was present.
    struct MockFetch {
        with_auth: (u16, String),
        no_auth: (u16, String),
        calls: RefCell<Vec<bool>>,
        urls: RefCell<Vec<String>>,
    }

    impl MockFetch {
        fn json(status: u16, body: &Value) -> MockFetch {
            let reply = (status, body.to_string());
            MockFetch {
                with_auth: reply.clone(),
                no_auth: reply,
                calls: RefCell::new(vec![]),
                urls: RefCell::new(vec![]),
            }
        }

        fn auth_aware(with_auth: (u16, Value), no_auth: (u16, Value)) -> MockFetch {
            MockFetch {
                with_auth: (with_auth.0, with_auth.1.to_string()),
                no_auth: (no_auth.0, no_auth.1.to_string()),
                calls: RefCell::new(vec![]),
                urls: RefCell::new(vec![]),
            }
        }

        fn auth_calls(&self) -> Vec<bool> {
            self.calls.borrow().clone()
        }
    }

    impl ReleaseFetch for MockFetch {
        fn get(&self, url: &str, headers: &[(String, String)]) -> Result<(u16, String), String> {
            self.urls.borrow_mut().push(url.to_string());
            let has = headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
            self.calls.borrow_mut().push(has);
            let reply = if has { &self.with_auth } else { &self.no_auth };
            Ok(reply.clone())
        }
    }

    fn sample_release() -> Value {
        json!({
            "tag_name": "v1.0.43",
            "published_at": "2026-05-01T00:00:00Z",
            "body": "Automated release for PR #43.",
            "assets": [
                {
                    "name": "phantombot-v1.0.43-linux-x64",
                    "browser_download_url": "https://example/phantombot-v1.0.43-linux-x64",
                    "size": 101_275_968u64,
                },
                {
                    "name": "phantombot-v1.0.43-linux-arm64",
                    "browser_download_url": "https://example/phantombot-v1.0.43-linux-arm64",
                    "size": 95_000_000u64,
                },
                {
                    "name": "SHA256SUMS",
                    "browser_download_url": "https://example/SHA256SUMS",
                    "size": 256,
                },
            ],
        })
    }

    fn opts(target: &str) -> FindLatestOpts<'_> {
        FindLatestOpts::new(target)
    }

    #[test]
    fn update_channel_accepts_only_the_two_rings() {
        assert_eq!(
            as_update_channel(&json!("stable")),
            Some(UpdateChannel::Stable)
        );
        assert_eq!(
            as_update_channel(&json!("preview")),
            Some(UpdateChannel::Preview)
        );
        for bad in [
            json!("prevew"),
            json!("PREVIEW"),
            json!(true),
            json!(""),
            Value::Null,
            json!(1),
        ] {
            assert_eq!(as_update_channel(&bad), None, "bad {bad}");
        }
    }

    #[test]
    fn phantombot_tag_is_exactly_v_major_minor_patch() {
        for t in ["v1.1.537", "v0.0.1", "v10.20.300"] {
            assert!(is_phantombot_release_tag(t), "{t}");
        }
        for t in [
            "app-v0.1.7",
            "app-v1.1.537",
            "app-feed-stable",
            "app-feed-preview",
            "1.1.537",
            "v1.1",
            "v1.1.537-rc1",
            "v1.1.537\n",
            "xv1.1.537",
            "phantomchat-v1.1.156",
            "",
        ] {
            assert!(!is_phantombot_release_tag(t), "{t}");
        }
    }

    #[test]
    fn detect_supported_arch_maps_only_shipped_arches() {
        assert_eq!(detect_supported_arch("x64"), Some("x64"));
        assert_eq!(detect_supported_arch("arm64"), Some("arm64"));
        assert_eq!(detect_supported_arch("ia32"), None);
        assert_eq!(detect_supported_arch("ppc64"), None);
    }

    #[test]
    fn detect_supported_target_matches_the_workflow() {
        assert_eq!(detect_supported_target("linux", "x64"), Some("linux-x64"));
        assert_eq!(
            detect_supported_target("linux", "arm64"),
            Some("linux-arm64")
        );
        assert_eq!(
            detect_supported_target("darwin", "arm64"),
            Some("darwin-arm64")
        );
        assert_eq!(detect_supported_target("darwin", "x64"), Some("darwin-x64"));
        assert_eq!(detect_supported_target("win32", "x64"), Some("windows-x64"));
        assert_eq!(
            detect_supported_target("win32", "arm64"),
            Some("windows-arm64")
        );
        assert_eq!(detect_supported_target("freebsd", "x64"), None);
        assert_eq!(detect_supported_target("win32", "ia32"), None);
    }

    #[test]
    fn release_asset_name_adds_exe_only_on_windows() {
        assert_eq!(
            release_asset_name("v1.2.3", "linux-x64"),
            "phantombot-v1.2.3-linux-x64"
        );
        assert_eq!(
            release_asset_name("v1.2.3", "darwin-x64"),
            "phantombot-v1.2.3-darwin-x64"
        );
        assert_eq!(
            release_asset_name("v1.2.3", "darwin-arm64"),
            "phantombot-v1.2.3-darwin-arm64"
        );
        assert_eq!(
            release_asset_name("v1.2.3", "windows-x64"),
            "phantombot-v1.2.3-windows-x64.exe"
        );
        assert_eq!(
            release_asset_name("v1.2.3", "windows-arm64"),
            "phantombot-v1.2.3-windows-arm64.exe"
        );
    }

    #[test]
    fn picks_the_target_binary_and_checksums() {
        let fetch = MockFetch::json(200, &sample_release());
        let r = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap();
        assert_eq!(r.version, "1.0.43");
        assert_eq!(r.tag, "v1.0.43");
        assert_eq!(r.published_at.as_deref(), Some("2026-05-01T00:00:00Z"));
        assert_eq!(r.binary.name, "phantombot-v1.0.43-linux-x64");
        assert_eq!(r.binary.url, "https://example/phantombot-v1.0.43-linux-x64");
        assert_eq!(r.binary.size, 101_275_968);
        assert_eq!(r.checksums.name, "SHA256SUMS");
        assert!(!r.prerelease);

        let arm = find_latest_release_with(&opts("linux-arm64"), &fetch, None).unwrap();
        assert_eq!(arm.binary.name, "phantombot-v1.0.43-linux-arm64");
    }

    #[test]
    fn resolves_the_windows_exe_asset() {
        let mut release = sample_release();
        release["assets"].as_array_mut().unwrap().push(json!({
            "name": "phantombot-v1.0.43-windows-x64.exe",
            "browser_download_url": "https://example/phantombot-v1.0.43-windows-x64.exe",
            "size": 90_000_000u64,
        }));
        let fetch = MockFetch::json(200, &release);
        let r = find_latest_release_with(&opts("windows-x64"), &fetch, None).unwrap();
        assert_eq!(r.binary.name, "phantombot-v1.0.43-windows-x64.exe");
        assert_eq!(
            r.binary.url,
            "https://example/phantombot-v1.0.43-windows-x64.exe"
        );
    }

    #[test]
    fn errors_when_the_target_asset_is_absent() {
        let mut partial = sample_release();
        partial["assets"] = json!([{
            "name": "SHA256SUMS",
            "browser_download_url": "https://example/SHA256SUMS",
            "size": 256,
        }]);
        let fetch = MockFetch::json(200, &partial);
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("phantombot-v1.0.43-linux-x64"), "{err}");
    }

    #[test]
    fn errors_when_sha256sums_is_missing() {
        let mut no_sums = sample_release();
        no_sums["assets"]
            .as_array_mut()
            .unwrap()
            .retain(|a| a["name"] != "SHA256SUMS");
        let fetch = MockFetch::json(200, &no_sums);
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("SHA256SUMS"), "{err}");
        assert!(err.contains("checksum verification"), "{err}");
    }

    #[test]
    fn api_error_statuses_map_to_their_hints() {
        let fetch = MockFetch::json(403, &json!({ "message": "rate limited" }));
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("GITHUB_TOKEN"), "{err}");

        let fetch = MockFetch::json(404, &json!({ "message": "not found" }));
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("no releases"), "{err}");

        let fetch = MockFetch::json(500, &json!({}));
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("GitHub API HTTP 500"), "{err}");

        let fetch = MockFetch::json(200, &json!(""));
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("missing tag_name or assets"), "{err}");
    }

    #[test]
    fn transport_error_names_the_url() {
        struct Boom;
        impl ReleaseFetch for Boom {
            fn get(&self, _: &str, _: &[(String, String)]) -> Result<(u16, String), String> {
                Err("dns boom".into())
            }
        }
        let err = find_latest_release_with(&opts("linux-x64"), &Boom, None).unwrap_err();
        assert!(
            err.starts_with("network error reaching https://api.github.com/"),
            "{err}"
        );
        assert!(err.contains("dns boom"), "{err}");
    }

    #[test]
    fn invalid_json_is_reported() {
        struct NotJson;
        impl ReleaseFetch for NotJson {
            fn get(&self, _: &str, _: &[(String, String)]) -> Result<(u16, String), String> {
                Ok((200, "<html>nope</html>".into()))
            }
        }
        let err = find_latest_release_with(&opts("linux-x64"), &NotJson, None).unwrap_err();
        assert!(err.starts_with("GitHub API returned non-JSON: "), "{err}");
    }

    #[test]
    fn token_401_retries_without_auth_and_succeeds() {
        let fetch = MockFetch::auth_aware(
            (401, json!({ "message": "Bad credentials" })),
            (200, sample_release()),
        );
        let r = find_latest_release_with(&opts("linux-x64"), &fetch, Some("ghs_tok")).unwrap();
        assert_eq!(r.version, "1.0.43");
        assert_eq!(fetch.auth_calls(), vec![true, false]);
    }

    #[test]
    fn token_403_retries_without_auth_and_succeeds() {
        let fetch = MockFetch::auth_aware(
            (403, json!({ "message": "rate limited" })),
            (200, sample_release()),
        );
        let r = find_latest_release_with(&opts("linux-x64"), &fetch, Some("ghs_tok")).unwrap();
        assert_eq!(r.version, "1.0.43");
        assert_eq!(fetch.auth_calls(), vec![true, false]);
    }

    #[test]
    fn token_401_then_unauth_403_reports_rate_limit_after_retry() {
        let fetch = MockFetch::auth_aware(
            (401, json!({ "message": "Bad credentials" })),
            (403, json!({ "message": "rate limited" })),
        );
        let err =
            find_latest_release_with(&opts("linux-x64"), &fetch, Some("ghs_tok")).unwrap_err();
        assert!(
            err.contains("even after retrying without GITHUB_TOKEN"),
            "{err}"
        );
    }

    #[test]
    fn token_401_then_unauth_401_is_labelled_unexpected() {
        let fetch = MockFetch::auth_aware(
            (401, json!({ "message": "Bad credentials" })),
            (401, json!({ "message": "Bad credentials" })),
        );
        let err =
            find_latest_release_with(&opts("linux-x64"), &fetch, Some("ghs_tok")).unwrap_err();
        assert!(err.contains("unauth retry also rejected"), "{err}");
    }

    #[test]
    fn without_token_401_is_a_single_call_with_401_error() {
        let fetch = MockFetch::auth_aware(
            (401, json!({ "message": "Bad credentials" })),
            (401, json!({ "message": "Bad credentials" })),
        );
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("401"), "{err}");
        assert_eq!(fetch.auth_calls(), vec![false]);
    }

    #[test]
    fn with_token_a_successful_call_does_not_retry() {
        let fetch = MockFetch::auth_aware(
            (200, sample_release()),
            (500, json!({ "message": "should never be called" })),
        );
        let r = find_latest_release_with(&opts("linux-x64"), &fetch, Some("ghs_tok")).unwrap();
        assert_eq!(r.version, "1.0.43");
        assert_eq!(fetch.auth_calls(), vec![true]);
    }

    #[test]
    fn opts_repo_overrides_the_default_repo() {
        let fetch = MockFetch::json(200, &sample_release());
        let mut o = opts("linux-x64");
        o.repo = Some("fakeorg/fakerepo");
        find_latest_release_with(&o, &fetch, None).unwrap();
        assert!(fetch.urls.borrow()[0].contains("fakeorg/fakerepo"));
    }

    #[test]
    fn env_repo_overrides_the_default_repo() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();
        let saved = std::env::var("PHANTOMBOT_UPDATE_REPO").ok();
        std::env::set_var("PHANTOMBOT_UPDATE_REPO", "envorg/envrepo");
        let fetch = MockFetch::json(200, &sample_release());
        let out = find_latest_release_with(&opts("linux-x64"), &fetch, None);
        match saved {
            Some(v) => std::env::set_var("PHANTOMBOT_UPDATE_REPO", v),
            None => std::env::remove_var("PHANTOMBOT_UPDATE_REPO"),
        }
        out.unwrap();
        assert!(fetch.urls.borrow()[0].contains("envorg/envrepo"));
    }

    #[test]
    fn default_channel_is_stable_and_hits_releases_latest() {
        let fetch = MockFetch::json(200, &sample_release());
        find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap();
        let url = fetch.urls.borrow()[0].clone();
        assert!(url.contains("/releases/latest"), "{url}");
        assert!(!url.contains("per_page"), "{url}");
    }

    #[test]
    fn stable_reports_prerelease_false_without_the_field() {
        let fetch = MockFetch::json(200, &sample_release());
        let r = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap();
        assert!(!r.prerelease);
    }

    fn prerelease_release() -> Value {
        let mut v = sample_release();
        v["tag_name"] = json!("v1.1.291");
        v["prerelease"] = json!(true);
        for a in v["assets"].as_array_mut().unwrap() {
            let name = a["name"].as_str().unwrap().replace("v1.0.43", "v1.1.291");
            a["name"] = json!(name);
        }
        v
    }

    fn promoted_release() -> Value {
        let mut v = sample_release();
        v["prerelease"] = json!(false);
        v
    }

    fn preview_opts(target: &str) -> FindLatestOpts<'_> {
        let mut o = FindLatestOpts::new(target);
        o.channel = UpdateChannel::Preview;
        o
    }

    #[test]
    fn preview_hits_the_list_and_takes_the_newest_entry() {
        let fetch = MockFetch::json(200, &json!([prerelease_release(), promoted_release()]));
        let r = find_latest_release_with(&preview_opts("linux-x64"), &fetch, None).unwrap();
        let url = fetch.urls.borrow()[0].clone();
        assert!(url.contains("/releases?per_page="), "{url}");
        assert!(!url.contains("/releases/latest"), "{url}");
        assert_eq!(r.version, "1.1.291");
        assert!(r.prerelease);
        assert_eq!(r.binary.name, "phantombot-v1.1.291-linux-x64");
    }

    #[test]
    fn preview_skips_drafts() {
        let mut draft = prerelease_release();
        draft["tag_name"] = json!("v1.1.292");
        draft["draft"] = json!(true);
        let fetch = MockFetch::json(200, &json!([draft, prerelease_release()]));
        let r = find_latest_release_with(&preview_opts("linux-x64"), &fetch, None).unwrap();
        assert_eq!(r.tag, "v1.1.291");
    }

    #[test]
    fn preview_accepts_an_already_promoted_release() {
        let fetch = MockFetch::json(200, &json!([promoted_release()]));
        let r = find_latest_release_with(&preview_opts("linux-x64"), &fetch, None).unwrap();
        assert_eq!(r.tag, "v1.0.43");
        assert!(!r.prerelease);
    }

    #[test]
    fn preview_errors_on_empty_list_and_all_drafts() {
        let fetch = MockFetch::json(200, &json!([]));
        let err = find_latest_release_with(&preview_opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("no releases found"), "{err}");

        let mut draft = prerelease_release();
        draft["draft"] = json!(true);
        let fetch = MockFetch::json(200, &json!([draft]));
        let err = find_latest_release_with(&preview_opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("drafts"), "{err}");
    }

    #[test]
    fn preview_errors_on_non_array_payload() {
        let fetch = MockFetch::json(200, &prerelease_release());
        let err = find_latest_release_with(&preview_opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("non-array"), "{err}");
    }

    #[test]
    fn preview_enforces_asset_requirements() {
        let mut no_sums = prerelease_release();
        no_sums["assets"]
            .as_array_mut()
            .unwrap()
            .retain(|a| a["name"] != "SHA256SUMS");
        let fetch = MockFetch::json(200, &json!([no_sums]));
        let err = find_latest_release_with(&preview_opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("SHA256SUMS"), "{err}");
    }

    fn app_release() -> Value {
        json!({
            "tag_name": "app-v0.1.7",
            "published_at": "2026-12-18T00:00:00Z",
            "body": "phantomyard-ai",
            "prerelease": false,
            "draft": false,
            "assets": [
                { "name": "Phantomyard_0.1.7_x64-setup.exe", "browser_download_url": "x", "size": 1 },
                { "name": "SHA256SUMS", "browser_download_url": "x", "size": 1 },
            ],
        })
    }

    #[test]
    fn preview_skips_app_releases_and_feed_pointers() {
        let feed = |ring: &str| {
            let mut f = app_release();
            f["tag_name"] = json!(format!("app-feed-{ring}"));
            f["prerelease"] = json!(true);
            f["assets"] = json!([{
                "name": "latest.json",
                "browser_download_url": "x",
                "size": 1,
            }]);
            f
        };
        let engine = {
            let mut e = sample_release();
            e["prerelease"] = json!(true);
            e
        };
        let fetch = MockFetch::json(
            200,
            &json!([
                app_release(),
                app_release(),
                feed("preview"),
                feed("stable"),
                engine
            ]),
        );
        let r = find_latest_release_with(&preview_opts("linux-x64"), &fetch, None).unwrap();
        assert_eq!(r.tag, "v1.0.43");
    }

    #[test]
    fn preview_with_only_app_releases_fails_instead_of_installing_one() {
        let fetch = MockFetch::json(200, &json!([app_release()]));
        let err = find_latest_release_with(&preview_opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("phantombot release"), "{err}");
    }

    #[test]
    fn stable_fails_closed_when_latest_points_at_an_app_release() {
        let fetch = MockFetch::json(200, &app_release());
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("app-v0.1.7"), "{err}");
        assert!(err.contains("not a phantombot release"), "{err}");
    }

    #[test]
    fn stable_follows_latest_backwards_after_a_rollback() {
        let mut older = sample_release();
        older["tag_name"] = json!("v1.0.42");
        for a in older["assets"].as_array_mut().unwrap() {
            let name = a["name"].as_str().unwrap().replace("v1.0.43", "v1.0.42");
            a["name"] = json!(name);
        }
        let fetch = MockFetch::json(200, &older);
        let r = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap();
        assert_eq!(r.tag, "v1.0.42");
    }

    #[test]
    fn unified_release_resolves_each_phantombot_target() {
        let tag = "v1.1.560";
        let mut assets: Vec<Value> = [
            "phantomyard-update.json",
            "phantomyard-v1.1.560-linux-x64.deb",
            "phantomyard-v1.1.560-linux-x64.AppImage",
            "phantomyard-v1.1.560-macos-arm64.dmg",
            "phantomyard-v1.1.560-macos-x64.app.tar.gz",
            "phantomyard-v1.1.560-windows-x64.exe",
        ]
        .iter()
        .map(|n| json!({ "name": n, "browser_download_url": format!("https://example/{n}"), "size": 1 }))
        .collect();
        for t in SUPPORTED_TARGETS {
            let n = release_asset_name(tag, t);
            assets.push(json!({ "name": n, "browser_download_url": format!("https://example/{n}"), "size": 1 }));
        }
        assets.push(json!({ "name": "SHA256SUMS", "browser_download_url": "https://example/SHA256SUMS", "size": 1 }));
        let unified = json!({
            "tag_name": tag,
            "published_at": "2026-12-19T00:00:00Z",
            "body": "phantombot + Phantomyard Desktop",
            "prerelease": true,
            "draft": false,
            "assets": assets,
        });

        for target in SUPPORTED_TARGETS {
            for channel in [UpdateChannel::Preview, UpdateChannel::Stable] {
                let body = if channel == UpdateChannel::Preview {
                    json!([unified])
                } else {
                    unified.clone()
                };
                let fetch = MockFetch::json(200, &body);
                let mut o = FindLatestOpts::new(target);
                o.channel = channel;
                let r = find_latest_release_with(&o, &fetch, None).unwrap();
                assert_eq!(r.tag, tag);
                assert_eq!(r.binary.name, release_asset_name(tag, target));
                assert!(r.binary.name.starts_with("phantombot-"));
                assert_eq!(r.checksums.name, "SHA256SUMS");
            }
        }
    }

    #[test]
    fn no_vault_means_no_secret_from_vault() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_persona_secret(dir.path(), "GITHUB_TOKEN"), None);
    }

    struct RawBody(&'static str);
    impl ReleaseFetch for RawBody {
        fn get(&self, _: &str, _: &[(String, String)]) -> Result<(u16, String), String> {
            Ok((200, self.0.to_string()))
        }
    }

    #[test]
    fn non_json_body_reports_the_runtime_parse_error() {
        // `Response.json()` in Bun: JSC parse wording, empty body special-cased.
        let err = find_latest_release_with(&opts("linux-x64"), &RawBody("<html>nope</html>"), None)
            .unwrap_err();
        assert_eq!(
            err,
            "GitHub API returned non-JSON: JSON Parse error: Unrecognized token '<'"
        );
        let err = find_latest_release_with(&opts("linux-x64"), &RawBody(""), None).unwrap_err();
        assert_eq!(
            err,
            "GitHub API returned non-JSON: Unexpected end of JSON input"
        );
        let err = find_latest_release_with(&opts("linux-x64"), &RawBody("  "), None).unwrap_err();
        assert_eq!(
            err,
            "GitHub API returned non-JSON: JSON Parse error: Unexpected EOF"
        );
    }

    #[test]
    fn missing_asset_names_join_as_empty_strings() {
        let mut body = sample_release();
        body["assets"] = json!([
            { "browser_download_url": "https://example/unnamed", "size": 1 },
            { "name": "SHA256SUMS", "browser_download_url": "https://example/SHA256SUMS", "size": 1 },
        ]);
        let fetch = MockFetch::json(200, &body);
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("(have: , SHA256SUMS)"), "{err}");

        // `have || "(none)"`: a list of blank names renders "(none)" too.
        body["assets"] = json!([{ "browser_download_url": "https://example/unnamed", "size": 1 }]);
        let fetch = MockFetch::json(200, &body);
        let err = find_latest_release_with(&opts("linux-x64"), &fetch, None).unwrap_err();
        assert!(err.contains("(have: (none))"), "{err}");
    }

    #[test]
    fn ambient_token_is_blocked_only_when_injected_by_another_persona() {
        let tracked = vec!["GITHUB_TOKEN".to_string()];
        assert!(ambient_github_token_allowed(VaultProvenance::default()));
        assert!(ambient_github_token_allowed(VaultProvenance {
            vault_tracked: &tracked,
            vault_loaded_persona_dir: true,
        }));
        assert!(!ambient_github_token_allowed(VaultProvenance {
            vault_tracked: &tracked,
            vault_loaded_persona_dir: false,
        }));
        let other = vec!["OTHER_SECRET".to_string()];
        assert!(ambient_github_token_allowed(VaultProvenance {
            vault_tracked: &other,
            vault_loaded_persona_dir: false,
        }));
    }

    #[test]
    fn the_app_and_the_small_build_never_take_each_others_file() {
        let app = release_asset_name("v1.1.600", DESKTOP_LINUX_TARGET);
        assert_eq!(app, "phantomyard-v1.1.600-linux-x64");
        // No PC detects as the app's target; only the app's own copy asks.
        assert!(!SUPPORTED_TARGETS.contains(&DESKTOP_LINUX_TARGET));
        for target in SUPPORTED_TARGETS {
            assert!(release_asset_name("v1.1.600", target).starts_with("phantombot-"));
        }
    }
}
