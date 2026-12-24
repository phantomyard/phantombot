//! Fetch an encrypted Blossom file and AES-256-GCM decrypt it
//! (`src/channels/phantomchat/blossomFetch.ts`).
//!
//! Candidate order mirrors the TypeScript: the primary URL first, then any
//! envelope mirrors, then hash-addressed GETs against the known Blossom server
//! list — that last group only when the sender supplied a sha256 to address by.
//! Blossom only ever sees ciphertext; the key and iv travelled inside the
//! gift-wrap envelope.

use std::time::{Duration, Instant};

use super::media;
use crate::channels::blossom_servers::{expand_blossom_fetch_urls, get_blossom_servers};
use crate::turn::harness::AbortSignal;

const KEY_BYTES: usize = 32;
const IV_BYTES: usize = 12;

/// The GET seam: tests drive candidate ordering without a network.
pub trait MediaFetcher {
    /// `Ok((status, body))` for any HTTP response; `Err(message)` for a
    /// failure before a response (timeout, DNS, TLS, …).
    fn get(&mut self, url: &str) -> Result<(u16, Vec<u8>), String>;
}

/// How often an in-flight request re-checks the turn's abort signal: the
/// signal has no wake-up of its own, so the request races a short sleep.
const ABORT_POLL: Duration = Duration::from_millis(20);

/// The real fetch: one HTTPS GET. With a `deadline`, the request *and its body
/// read* stop once that instant passes; with an `abort` signal, they stop as
/// soon as the turn aborts. Both are raced inside the fetcher, so a stalled
/// server cannot hold the blocking worker past the shared `voice.sttTimeoutMs`
/// budget (`BLOSSOM_FETCH_TIMEOUT_MS` is only for resolving the known-server
/// list).
#[derive(Clone)]
pub struct ReqwestMediaFetcher {
    pub deadline: Option<Instant>,
    pub abort: Option<AbortSignal>,
}

impl ReqwestMediaFetcher {
    pub fn bounded(deadline: Instant, abort: AbortSignal) -> Self {
        Self {
            deadline: Some(deadline),
            abort: Some(abort),
        }
    }
}

impl MediaFetcher for ReqwestMediaFetcher {
    fn get(&mut self, url: &str) -> Result<(u16, Vec<u8>), String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let deadline = self.deadline;
        let abort = self.abort.clone();
        rt.block_on(async move {
            let client = reqwest::Client::builder()
                .build()
                .map_err(|e| e.to_string())?;
            let work = async {
                let res = client.get(url).send().await.map_err(|e| e.to_string())?;
                let status = res.status().as_u16();
                let body = res.bytes().await.map_err(|e| e.to_string())?;
                Ok::<(u16, Vec<u8>), String>((status, body.to_vec()))
            };
            tokio::pin!(work);
            loop {
                if abort.as_ref().is_some_and(|signal| signal.is_aborted()) {
                    return Err("blossom fetch aborted".to_owned());
                }
                let wait = match deadline {
                    Some(at) => {
                        let left = at.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            return Err("blossom fetch timed out".to_owned());
                        }
                        left.min(ABORT_POLL)
                    }
                    None => ABORT_POLL,
                };
                tokio::select! {
                    done = &mut work => return done,
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        })
    }
}

/// `Buffer.from(hex, "hex")`: reads pairs while both characters are hex digits.
fn hex_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        let pair = std::str::from_utf8(&bytes[i..i + 2]).unwrap_or("");
        match u8::from_str_radix(pair, 16) {
            Ok(byte) => out.push(byte),
            Err(_) => break,
        }
        i += 2;
    }
    out
}

fn is_hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Fetch every candidate in order until one yields decryptable plaintext.
fn try_candidates(
    candidates: &[String],
    key: &[u8; KEY_BYTES],
    iv: &[u8; IV_BYTES],
    expected: Option<&str>,
    fetcher: &mut dyn MediaFetcher,
    aborted: Option<&dyn Fn() -> bool>,
    errors: &mut Vec<String>,
) -> Option<Vec<u8>> {
    for candidate in candidates {
        if aborted.is_some_and(|aborted| aborted()) {
            errors.push("blossom fetch aborted".to_owned());
            return None;
        }
        let (status, ciphertext) = match fetcher.get(candidate) {
            Ok(response) => response,
            Err(error) => {
                errors.push(format!("{candidate}: {error}"));
                continue;
            }
        };
        if !(200..300).contains(&status) {
            errors.push(format!("{candidate}: HTTP {status}"));
            continue;
        }
        // Blossom is content-addressed by sha256 of the encrypted bytes:
        // checking catches a corrupt or wrong-blob fetch before decrypting.
        if let Some(expected) = expected {
            if !media::sha256_hex(&ciphertext).eq_ignore_ascii_case(expected) {
                errors.push(format!("{candidate}: sha256 mismatch"));
                continue;
            }
        }
        match media::decrypt_file(&ciphertext, key, iv, None) {
            Ok(plaintext) => return Some(plaintext),
            Err(error) => errors.push(format!("{candidate}: {error}")),
        }
    }
    None
}

/// Fetch and decrypt the file described by an inbound media descriptor.
///
/// `mirrors` are the envelope-supplied URLs; `known_servers` overrides the
/// cached Blossom list for hash-GET fallback (tests pass theirs; `None` reads
/// the cached list and only when `expected_sha256` can actually address).
#[allow(clippy::too_many_arguments)]
pub fn fetch_and_decrypt_blossom(
    url: &str,
    key_hex: &str,
    iv_hex: &str,
    expected_sha256: Option<&str>,
    mirrors: &[String],
    known_servers: Option<&[String]>,
    fetcher: &mut dyn MediaFetcher,
    aborted: Option<&dyn Fn() -> bool>,
) -> Result<Vec<u8>, String> {
    let key = hex_bytes(key_hex);
    let iv = hex_bytes(iv_hex);
    if key.len() != KEY_BYTES {
        return Err(format!(
            "blossom: bad key length {} (want {KEY_BYTES})",
            key.len()
        ));
    }
    if iv.len() != IV_BYTES {
        return Err(format!(
            "blossom: bad iv length {} (want {IV_BYTES})",
            iv.len()
        ));
    }
    let key: [u8; KEY_BYTES] = key.try_into().map_err(|_| "blossom: bad key".to_string())?;
    let iv: [u8; IV_BYTES] = iv.try_into().map_err(|_| "blossom: bad iv".to_string())?;
    let expected = expected_sha256.map(str::to_ascii_lowercase);
    let expected_ref = expected.as_deref();
    let mut errors = Vec::new();

    // Happy path: primary URL and envelope mirrors only. The known-server
    // list is not resolved until those fail and a sha256 exists to hash-GET by.
    let direct = expand_blossom_fetch_urls(url, None, Some(mirrors), &[]);
    if let Some(plaintext) = try_candidates(
        &direct,
        &key,
        &iv,
        expected_ref,
        fetcher,
        aborted,
        &mut errors,
    ) {
        return Ok(plaintext);
    }
    if aborted.is_some_and(|aborted| aborted()) {
        return Err("blossom fetch aborted".to_owned());
    }

    if let Some(sha) = expected_ref.filter(|sha| is_hex_sha256(sha)) {
        let known = match known_servers {
            Some(servers) => servers.to_vec(),
            None => get_blossom_servers(None),
        };
        let hashes: Vec<String> = expand_blossom_fetch_urls("", Some(sha), None, &known)
            .into_iter()
            .filter(|candidate| !candidate.is_empty() && !direct.contains(candidate))
            .collect();
        if let Some(plaintext) = try_candidates(
            &hashes,
            &key,
            &iv,
            expected_ref,
            fetcher,
            aborted,
            &mut errors,
        ) {
            return Ok(plaintext);
        }
    }
    if aborted.is_some_and(|aborted| aborted()) {
        return Err("blossom fetch aborted".to_owned());
    }

    Err(format!("blossom fetch failed: {}", errors.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Response = Result<(u16, Vec<u8>), String>;

    struct Stub {
        responses: Vec<(&'static str, Response)>,
        calls: Vec<String>,
    }

    impl Stub {
        fn new(responses: Vec<(&'static str, Response)>) -> Self {
            Self {
                responses,
                calls: Vec::new(),
            }
        }
    }

    impl MediaFetcher for Stub {
        fn get(&mut self, url: &str) -> Result<(u16, Vec<u8>), String> {
            self.calls.push(url.to_owned());
            for (prefix, response) in &self.responses {
                if url.starts_with(prefix) {
                    return response.clone();
                }
            }
            Err("unexpected".into())
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn encrypted(plaintext: &[u8]) -> (Vec<u8>, String, String, String) {
        let file = media::encrypt_file(plaintext).unwrap();
        (
            file.ciphertext,
            hex(&file.key),
            hex(&file.iv),
            file.sha256_hex,
        )
    }

    #[test]
    fn fetches_the_primary_url_and_decrypts() {
        let (ciphertext, key_hex, iv_hex, sha) = encrypted(b"hello voice");
        let mut stub = Stub::new(vec![(
            "https://primary.example/abc",
            Ok((200, ciphertext.clone())),
        )]);
        let plain = fetch_and_decrypt_blossom(
            "https://primary.example/abc",
            &key_hex,
            &iv_hex,
            Some(&sha),
            &[],
            Some(&[]),
            &mut stub,
            None,
        )
        .unwrap();
        assert_eq!(plain, b"hello voice");
        assert_eq!(stub.calls, ["https://primary.example/abc"]);
    }

    #[test]
    fn falls_back_to_a_mirror_when_the_primary_fails() {
        let (ciphertext, key_hex, iv_hex, sha) = encrypted(b"mirror");
        let mut stub = Stub::new(vec![
            ("https://primary.example", Ok((404, Vec::new()))),
            ("https://mirror.example", Ok((200, ciphertext.clone()))),
        ]);
        let plain = fetch_and_decrypt_blossom(
            "https://primary.example/abc",
            &key_hex,
            &iv_hex,
            Some(&sha),
            &["https://mirror.example/abc".to_owned()],
            Some(&[]),
            &mut stub,
            None,
        )
        .unwrap();
        assert_eq!(plain, b"mirror");
        assert_eq!(stub.calls.len(), 2);
    }

    #[test]
    fn rejects_a_sha_mismatch_and_continues() {
        let (ciphertext, key_hex, iv_hex, sha) = encrypted(b"real");
        let mut stub = Stub::new(vec![
            ("https://bad.example", Ok((200, vec![7u8; 64]))),
            ("https://good.example", Ok((200, ciphertext.clone()))),
        ]);
        let plain = fetch_and_decrypt_blossom(
            "https://bad.example/abc",
            &key_hex,
            &iv_hex,
            Some(&sha),
            &["https://good.example/abc".to_owned()],
            Some(&[]),
            &mut stub,
            None,
        )
        .unwrap();
        assert_eq!(plain, b"real");
    }

    #[test]
    fn falls_back_to_hash_addressed_gets_when_primary_and_mirrors_fail() {
        let (ciphertext, key_hex, iv_hex, sha) = encrypted(b"hash me");
        let hash_url = format!("https://known.example/{sha}");
        let mut stub = Stub::new(vec![(
            "https://known.example",
            Ok((200, ciphertext.clone())),
        )]);
        let known = ["https://known.example".to_owned()];
        let plain = fetch_and_decrypt_blossom(
            "https://gone.example/abc",
            &key_hex,
            &iv_hex,
            Some(&sha),
            &[],
            Some(&known),
            &mut stub,
            None,
        )
        .unwrap();
        assert_eq!(plain, b"hash me");
        assert_eq!(stub.calls, ["https://gone.example/abc", hash_url.as_str()]);
    }

    #[test]
    fn skips_the_known_server_list_without_a_sha256() {
        let (ciphertext, key_hex, iv_hex, _) = encrypted(b"no sha");
        let mut stub = Stub::new(vec![(
            "https://primary.example",
            Ok((200, ciphertext.clone())),
        )]);
        let plain = fetch_and_decrypt_blossom(
            "https://primary.example/abc",
            &key_hex,
            &iv_hex,
            None,
            &[],
            Some(&[]),
            &mut stub,
            None,
        )
        .unwrap();
        assert_eq!(plain, b"no sha");
        assert_eq!(stub.calls, ["https://primary.example/abc"]);
    }

    #[test]
    fn refuses_bad_key_and_iv_lengths() {
        let mut stub = Stub::new(vec![]);
        let err = fetch_and_decrypt_blossom(
            "https://x/y",
            "abcd",
            &"00".repeat(12),
            None,
            &[],
            Some(&[]),
            &mut stub,
            None,
        )
        .unwrap_err();
        assert_eq!(err, "blossom: bad key length 2 (want 32)");
        let err = fetch_and_decrypt_blossom(
            "https://x/y",
            &"00".repeat(32),
            "abcd",
            None,
            &[],
            Some(&[]),
            &mut stub,
            None,
        )
        .unwrap_err();
        assert_eq!(err, "blossom: bad iv length 2 (want 12)");
        assert!(stub.calls.is_empty());
    }

    #[test]
    fn an_aborted_signal_stops_further_candidates() {
        struct Flip {
            aborted: std::rc::Rc<std::cell::Cell<bool>>,
            calls: usize,
        }
        impl MediaFetcher for Flip {
            fn get(&mut self, _: &str) -> Result<(u16, Vec<u8>), String> {
                self.calls += 1;
                self.aborted.set(true);
                Ok((404, Vec::new()))
            }
        }
        let (_, key_hex, iv_hex, _) = encrypted(b"never fetched");
        let flag = std::rc::Rc::new(std::cell::Cell::new(false));
        let mut fetcher = Flip {
            aborted: flag.clone(),
            calls: 0,
        };
        let aborted = || flag.get();
        let err = fetch_and_decrypt_blossom(
            "https://a.example/x",
            &key_hex,
            &iv_hex,
            None,
            &["https://b.example/x".to_owned()],
            Some(&[]),
            &mut fetcher,
            Some(&aborted),
        )
        .unwrap_err();
        assert_eq!(err, "blossom fetch aborted");
        assert_eq!(fetcher.calls, 1);
    }

    #[test]
    fn every_candidate_failing_reports_all_errors() {
        let (ciphertext, key_hex, iv_hex, _) = encrypted(b"never");
        let mut stub = Stub::new(vec![
            ("https://a.example", Ok((500, Vec::new()))),
            ("https://b.example", Err("connection refused".into())),
            ("https://c.example", Ok((200, ciphertext))),
        ]);
        let err = fetch_and_decrypt_blossom(
            "https://a.example/x",
            &key_hex,
            &iv_hex,
            Some(&"0".repeat(64)),
            &[
                "https://b.example/x".to_owned(),
                "https://c.example/x".to_owned(),
            ],
            Some(&[]),
            &mut stub,
            None,
        )
        .unwrap_err();
        assert_eq!(
            err,
            "blossom fetch failed: https://a.example/x: HTTP 500; https://b.example/x: connection refused; https://c.example/x: sha256 mismatch"
        );
    }

    /// A listener that accepts one connection and never answers: a stalled
    /// Blossom server, held open long enough for the client to give up.
    fn stalled_server() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(3));
                drop(stream);
            }
        });
        format!("http://{addr}/x")
    }

    #[test]
    fn a_stalled_server_hits_the_deadline_inside_the_fetcher() {
        let url = stalled_server();
        let mut fetcher = ReqwestMediaFetcher::bounded(
            Instant::now() + Duration::from_millis(250),
            AbortSignal::new(),
        );
        let started = Instant::now();
        let err = fetcher.get(&url).unwrap_err();
        let waited = started.elapsed();
        assert!(err.contains("timed out"), "{err}");
        assert!(waited < Duration::from_millis(1500), "waited {waited:?}");
    }

    #[test]
    fn an_aborted_turn_stops_a_stalled_request_before_the_deadline() {
        let url = stalled_server();
        let signal = AbortSignal::new();
        let abort_signal = signal.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            abort_signal.abort();
        });
        let mut fetcher =
            ReqwestMediaFetcher::bounded(Instant::now() + Duration::from_secs(3), signal);
        let started = Instant::now();
        let err = fetcher.get(&url).unwrap_err();
        let waited = started.elapsed();
        assert!(err.contains("aborted"), "{err}");
        assert!(waited < Duration::from_secs(1), "waited {waited:?}");
    }
}
