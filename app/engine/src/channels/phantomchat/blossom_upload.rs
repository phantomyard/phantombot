//! Encrypt a voice note and upload it to Blossom
//! (`src/channels/phantomchat/blossomUpload.ts`, and `uploadVoiceNote` in
//! `transport.ts`). The servers only ever see ciphertext.

use std::time::{Duration, Instant};

use base64::Engine;
use nostr::{JsonUtil, Keys};
use serde_json::{json, Map, Value};

use super::crypto::upload_authorization;
use crate::audio::SynthesizedAudio;
use crate::channels::blossom_servers::{get_blossom_servers, BLOSSOM_MIRROR_MIN};
use crate::channels::file_encrypt::encrypt_file_bytes;
use crate::channels::ogg_opus::{ogg_opus_duration_seconds, ogg_opus_waveform_base64};
use crate::log;
use crate::turn::harness::AbortSignal;

/// How long the signed permission lasts. A server would refuse the upload after
/// that, so it also bounds the request: TypeScript has no limit, and one hung
/// server would hold the reply forever.
const AUTH_EXPIRATION_SEC: u64 = 300;
const ABORT_POLL: Duration = Duration::from_millis(20);
const WAVEFORM_BARS: usize = 100;

/// The PUT seam: tests answer for the servers.
pub trait BlossomPut: Send + Sync {
    /// The status and body of any response, or why there was none.
    fn put(
        &self,
        url: &str,
        authorization: &str,
        mime: &str,
        body: &[u8],
        abort: &AbortSignal,
    ) -> Result<(u16, String), String>;
}

pub struct ReqwestBlossomPut;

impl BlossomPut for ReqwestBlossomPut {
    fn put(
        &self,
        url: &str,
        authorization: &str,
        mime: &str,
        body: &[u8],
        abort: &AbortSignal,
    ) -> Result<(u16, String), String> {
        crate::telegram_send::ensure_crypto_provider();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(AUTH_EXPIRATION_SEC);
        let request = async {
            let res = reqwest::Client::new()
                .put(url)
                .header("authorization", authorization)
                .header("content-type", mime)
                .body(body.to_vec())
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let status = res.status().as_u16();
            Ok((status, res.text().await.map_err(|e| e.to_string())?))
        };
        rt.block_on(async {
            tokio::pin!(request);
            loop {
                if abort.is_aborted() {
                    return Err("upload aborted".to_owned());
                }
                if Instant::now() >= deadline {
                    return Err("upload timed out".to_owned());
                }
                tokio::select! {
                    done = &mut request => return done,
                    _ = tokio::time::sleep(ABORT_POLL) => {}
                }
            }
        })
    }
}

/// `uploadToBlossom`: to the first servers of the list at once, so one of them
/// can disappear. The URLs that took it, in list order.
fn upload(
    ciphertext: &[u8],
    sha256_hex: &str,
    keys: &Keys,
    mime: &str,
    servers: &[String],
    abort: &AbortSignal,
    http: &dyn BlossomPut,
) -> Result<Vec<String>, String> {
    let now_ms = crate::js::now_ms() as u64;
    let slip = upload_authorization(keys, sha256_hex, AUTH_EXPIRATION_SEC, now_ms)
        .map_err(|error| format!("{error:?}"))?;
    let slip = base64::engine::general_purpose::STANDARD.encode(slip.as_json());
    let authorization = format!("Nostr {slip}");
    let one = |server: &String| -> Result<String, String> {
        let url = format!("{server}/upload");
        let (status, body) = http.put(&url, &authorization, mime, ciphertext, abort)?;
        if !(200..300).contains(&status) {
            return Err(format!("{server}: HTTP {status}"));
        }
        let answer: Value = serde_json::from_str(&body).map_err(|e| format!("{server}: {e}"))?;
        match answer["url"].as_str() {
            Some(url) if !url.is_empty() => Ok(url.to_owned()),
            _ => Err(format!("{server}: no url in response")),
        }
    };
    let targets = &servers[..servers.len().min(BLOSSOM_MIRROR_MIN)];
    let answers: Vec<_> = std::thread::scope(|scope| {
        let legs: Vec<_> = targets
            .iter()
            .map(|server| scope.spawn(crate::engine_scope::inherit_scope(move || one(server))))
            .collect();
        let join = |leg: std::thread::ScopedJoinHandle<'_, _>| {
            leg.join().unwrap_or_else(|_| Err("upload panicked".into()))
        };
        legs.into_iter().map(join).collect()
    });
    // It stopped every leg, so what did arrive is not worth announcing.
    if abort.is_aborted() {
        return Err("upload aborted".into());
    }
    let (mut mirrors, mut errors) = (Vec::new(), Vec::new());
    for answer in answers {
        match answer {
            Ok(url) if mirrors.contains(&url) => {}
            Ok(url) => mirrors.push(url),
            Err(error) => errors.push(error),
        }
    }
    if mirrors.is_empty() {
        log::warn(
            "phantomchat: blossom upload failed on all servers",
            &[("servers", json!(targets.len()))],
        );
        return Err(format!("all blossom servers failed: {}", errors.join("; ")));
    }
    Ok(mirrors)
}

/// An uploaded voice note, and what a reader needs to play it.
#[derive(Debug)]
pub struct VoiceNote {
    shared: Map<String, Value>,
    key_hex: String,
    iv_hex: String,
}

impl VoiceNote {
    /// `sendVoice`: a direct message carries the metadata as a JSON string.
    pub fn direct_envelope(&self, from: &str, to: &str, now_ms: u64) -> String {
        let mut file = self.shared.clone();
        file.insert("key".into(), json!(self.key_hex));
        file.insert("iv".into(), json!(self.iv_hex));
        // So the app never guesses between a voice note and an audio file.
        file.insert("mediaType".into(), json!("voice"));
        json!({
            "id": format!("pc-{now_ms}-{}", short_id()),
            "from": from, "to": to, "type": "voice",
            "content": Value::Object(file).to_string(),
            "timestamp": now_ms,
        })
        .to_string()
    }

    /// `sendGroupVoice`: a group message carries it as an object, with other
    /// names for the key. The app drops the file without them.
    pub fn group_payload(&self, now_ms: u64) -> String {
        let mut file = self.shared.clone();
        file.insert("keyHex".into(), json!(self.key_hex));
        file.insert("ivHex".into(), json!(self.iv_hex));
        json!({
            "content": "", "type": "voice",
            "id": format!("grp-{now_ms}-{}", short_id()),
            "timestamp": now_ms, "fileMetadata": file,
        })
        .to_string()
    }
}

fn short_id() -> String {
    format!("{:06x}", rand::random::<u32>() & 0x00ff_ffff)
}

/// `uploadVoiceNote`. `servers` overrides the published list.
pub fn upload_voice_note(
    audio: &SynthesizedAudio,
    keys: &Keys,
    servers: Option<&[String]>,
    abort: &AbortSignal,
    http: &dyn BlossomPut,
) -> Result<VoiceNote, String> {
    let mime = match audio.mime.as_str() {
        "" => "audio/ogg",
        mime => mime,
    };
    let file = encrypt_file_bytes(&audio.data);
    let servers = get_blossom_servers(servers);
    let sha256 = &file.sha256_hex;
    let mirrors = upload(&file.ciphertext, sha256, keys, mime, &servers, abort, http)?;
    let mut shared = Map::new();
    shared.insert("url".into(), json!(mirrors[0]));
    shared.insert("sha256".into(), json!(sha256));
    shared.insert("mimeType".into(), json!(mime));
    shared.insert("size".into(), json!(audio.data.len()));
    shared.insert("servers".into(), json!(mirrors));
    // Left out when the audio cannot be read, rather than showing 0:00.
    let duration = ogg_opus_duration_seconds(&audio.data);
    if duration > 0 {
        shared.insert("duration".into(), json!(duration));
    }
    let waveform = ogg_opus_waveform_base64(&audio.data, WAVEFORM_BARS);
    if !waveform.is_empty() {
        shared.insert("waveform".into(), json!(waveform));
    }
    Ok(VoiceNote {
        shared,
        key_hex: file.key_hex,
        iv_hex: file.iv_hex,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::channels::phantomchat::envelope::{parse_envelope, Envelope, MediaKind};
    use crate::channels::phantomchat::media;
    use std::sync::Mutex;

    /// Servers that answer by host name, and keep what they were sent.
    #[derive(Default)]
    pub(crate) struct Servers {
        pub puts: Mutex<Vec<(String, String, Vec<u8>)>>,
    }

    impl BlossomPut for Servers {
        fn put(
            &self,
            url: &str,
            authorization: &str,
            _: &str,
            body: &[u8],
            abort: &AbortSignal,
        ) -> Result<(u16, String), String> {
            let put = (url.to_owned(), authorization.to_owned(), body.to_vec());
            self.puts.lock().unwrap().push(put);
            if url.contains("down") {
                return Err("connection refused".into());
            }
            if url.contains("full") {
                return Ok((507, String::new()));
            }
            if url.contains("mute") {
                return Ok((200, "{}".into()));
            }
            if url.contains("stopped") {
                abort.abort();
            }
            let blob = url.replace("/upload", "/blob");
            Ok((
                200,
                json!({ "url": blob, "sha256": "not ours" }).to_string(),
            ))
        }
    }

    fn send(hosts: &[&str]) -> (Result<VoiceNote, String>, Servers, Keys) {
        let (keys, servers) = (Keys::generate(), Servers::default());
        let audio = SynthesizedAudio {
            data: b"spoken".to_vec(),
            mime: String::new(),
        };
        let hosts: Vec<String> = hosts.iter().map(|h| format!("https://{h}")).collect();
        let note = upload_voice_note(&audio, &keys, Some(&hosts), &AbortSignal::new(), &servers);
        (note, servers, keys)
    }

    #[test]
    fn both_shapes_of_a_voice_note_open_with_the_key_they_carry() {
        let (note, servers, _) = send(&["one", "two", "three"]);
        let note = note.unwrap();
        let puts = servers.puts.into_inner().unwrap();
        // Two mirrors are enough.
        assert_eq!(puts.len(), 2);
        assert_ne!(puts[0].2, b"spoken");
        for content in [note.direct_envelope("me", "you", 7), note.group_payload(7)] {
            let Envelope::Media { media, id, .. } = parse_envelope(&content) else {
                panic!("not a file: {content}");
            };
            assert!(id.is_some());
            assert_eq!(media.kind, MediaKind::Voice);
            assert_eq!(media.mime_type, "audio/ogg");
            assert_eq!(media.size, Some(6.0));
            assert_eq!(media.url, "https://one/blob");
            assert_eq!(media.servers, ["https://one/blob", "https://two/blob"]);
            let opened = open(&media.key_hex, &media.iv_hex, &media.sha256, &puts[0].2);
            assert_eq!(opened, b"spoken");
        }
    }

    pub(crate) fn open(key: &str, iv: &str, sha256: &str, body: &[u8]) -> Vec<u8> {
        let bytes = |hex: &str| -> Vec<u8> {
            let digit = |i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap();
            (0..hex.len()).step_by(2).map(digit).collect()
        };
        let (key, iv) = (bytes(key), bytes(iv));
        let (key, iv) = (key.try_into().unwrap(), iv.try_into().unwrap());
        media::decrypt_file(body, &key, &iv, Some(sha256)).unwrap()
    }

    #[test]
    fn the_permission_is_signed_by_the_phantom_for_this_file() {
        let (note, servers, keys) = send(&["one"]);
        let note = note.unwrap();
        let puts = servers.puts.into_inner().unwrap();
        let slip = puts[0].1.strip_prefix("Nostr ").unwrap();
        let slip = base64::engine::general_purpose::STANDARD
            .decode(slip)
            .unwrap();
        let slip = nostr::Event::from_json(slip).unwrap();
        slip.verify().unwrap();
        assert_eq!(slip.pubkey, keys.public_key());
        assert_eq!(slip.kind.as_u16(), 24242);
        let tags: Vec<_> = slip.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        assert_eq!(tags[0], ["t", "upload"]);
        assert_eq!(tags[1], ["x", note.shared["sha256"].as_str().unwrap()]);
        let expires: u64 = tags[2][1].parse().unwrap();
        assert_eq!(expires - slip.created_at.as_secs(), 300);
    }

    #[test]
    fn one_server_is_enough_and_none_is_an_error() {
        let (note, ..) = send(&["down", "two"]);
        assert_eq!(note.unwrap().shared["servers"], json!(["https://two/blob"]));
        let (note, ..) = send(&["full", "mute"]);
        let error = note.unwrap_err();
        assert!(error.contains("full: HTTP 507"), "{error}");
        assert!(error.contains("mute: no url"), "{error}");
        let (note, ..) = send(&["one", "stopped"]);
        assert_eq!(note.unwrap_err(), "upload aborted");
    }
}
