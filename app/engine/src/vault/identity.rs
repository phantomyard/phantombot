//! `lib/personaIdentity.ts`: the persona's secret key in
//! `<personaDir>/identity.json`.
//!
//! identity.json is the one file whose loss makes every secret unrecoverable,
//! so an existing one is never written to, whatever it holds. [`read_secret`]
//! only reads. [`get_or_create`] adds a missing file, from the legacy
//! `phantomchat.json` nsec or a fresh key, and fails closed on one it cannot
//! read.

use std::io::Write;
use std::path::Path;

pub const IDENTITY_FILE: &str = "identity.json";

/// Legacy channel file that used to be the sole nsec home.
const LEGACY_PHANTOMCHAT_FILE: &str = "phantomchat.json";

/// `readNsecFromJson`: the trimmed, non-empty string `nsec`, not yet decoded.
pub(crate) fn read_nsec(path: &Path) -> Option<String> {
    let raw = std::fs::read(path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&raw)).ok()?;
    let nsec = crate::js::trim(parsed.get("nsec")?.as_str()?);
    (!nsec.is_empty()).then(|| nsec.to_string())
}

/// `createPersonaIdentityIfAbsent`: put `nsec` in identity.json ONLY IF there
/// is no such file, and return the nsec that is on disk afterwards (ours, or
/// the incumbent's).
///
/// A private tempfile is locked to the current user, then hard-linked into
/// place: the link is atomic and fails when the target exists, so exactly one
/// racer wins and the others adopt its key. A present file whose nsec cannot
/// be read is an error, never our own key: that key is not on disk, and rows
/// encrypted under it would be lost.
pub fn create_if_absent(persona_dir: &Path, nsec: &str) -> Result<String, String> {
    std::fs::create_dir_all(persona_dir).map_err(|e| e.to_string())?;
    let path = persona_dir.join(IDENTITY_FILE);
    let mut builder = tempfile::Builder::new();
    builder.prefix("identity.json.").suffix(".tmp");
    // Mode 0600 on Unix; deleted on drop, which every return below runs.
    let mut tmp = builder
        .tempfile_in(persona_dir)
        .map_err(|e| e.to_string())?;
    let body = serde_json::json!({ "nsec": nsec });
    let text = serde_json::to_string_pretty(&body).map_err(|e| e.to_string())?;
    writeln!(tmp, "{text}").map_err(|e| e.to_string())?;
    // The vault is written with synchronous=FULL; its key must not be the
    // part a power cut loses.
    tmp.as_file().sync_all().map_err(|e| e.to_string())?;
    // Closed before icacls and the link, which Windows may refuse on an open
    // file.
    let tmp = tmp.into_temp_path();
    crate::file_permissions::restrict_file_to_current_user(&tmp.to_string_lossy())?;
    match std::fs::hard_link(&tmp, &path) {
        Ok(()) => Ok(nsec.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read_nsec(&path).ok_or_else(|| {
                format!(
                    "identity.json exists at {} but its nsec is unreadable; refusing to return a transient identity that would orphan encrypted vault data",
                    path.display()
                )
            })
        }
        Err(e) => Err(e.to_string()),
    }
}

/// `getOrCreatePersonaIdentity`: identity.json, else the legacy
/// `phantomchat.json` nsec copied into it, else a fresh key.
pub fn get_or_create(persona_dir: &Path) -> Result<[u8; 32], String> {
    let nsec = match read_nsec(&persona_dir.join(IDENTITY_FILE)) {
        Some(existing) => existing,
        None => {
            let nsec = read_nsec(&persona_dir.join(LEGACY_PHANTOMCHAT_FILE))
                .unwrap_or_else(|| encode_nsec(&generate_secret()));
            create_if_absent(persona_dir, &nsec)?
        }
    };
    decode_secret(&nsec).ok_or_else(|| {
        format!(
            "the nsec in {} is not a valid secret key",
            persona_dir.join(IDENTITY_FILE).display()
        )
    })
}

/// `generateSecretKey`: 32 random bytes that are a valid secp256k1 secret.
pub(crate) fn generate_secret() -> [u8; 32] {
    loop {
        let key: [u8; 32] = rand::random();
        if valid_scalar(&key) {
            return key;
        }
    }
}

/// NIP-19 `nsec` encode (lowercase bech32).
pub fn encode_nsec(key: &[u8; 32]) -> String {
    let mut words = Vec::with_capacity(58);
    let (mut acc, mut bits) = (0u32, 0);
    for &b in key {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            words.push(((acc >> bits) & 31) as u8);
        }
        acc &= (1 << bits) - 1;
    }
    if bits > 0 {
        words.push(((acc << (5 - bits)) & 31) as u8);
    }
    let mut check = NSEC_HRP.to_vec();
    check.extend_from_slice(&words);
    check.extend_from_slice(&[0; 6]);
    let sum = polymod(&check) ^ 1;
    words.extend((0..6).map(|i| ((sum >> (5 * (5 - i))) & 31) as u8));
    let data = words.iter().map(|&w| CHARSET[w as usize] as char);
    "nsec1".chars().chain(data).collect()
}

/// `readNsecFromJson` + `identityFromNsec`: the key in an EXISTING
/// identity.json, or `None`. Never creates or migrates anything.
pub fn read_secret(persona_dir: &Path) -> Option<[u8; 32]> {
    decode_secret(&read_nsec(&persona_dir.join(IDENTITY_FILE))?)
}

/// `identityFromNsec`: bech32 `nsec1…` or 64 hex digits, holding a valid
/// secp256k1 secret.
pub(crate) fn decode_secret(nsec: &str) -> Option<[u8; 32]> {
    let key = if nsec.starts_with("nsec1") {
        decode_nsec(nsec)?
    } else if nsec.len() == 64 && nsec.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut k = [0u8; 32];
        for (i, chunk) in nsec.as_bytes().chunks(2).enumerate() {
            k[i] = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
        }
        k
    } else {
        return None;
    };
    valid_scalar(&key).then_some(key)
}

/// secp256k1 group order n. A secret must be in 1..n-1 or `getPublicKey` throws.
const ORDER: [u8; 32] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE,
    0xBA, 0xAE, 0xDC, 0xE6, 0xAF, 0x48, 0xA0, 0x3B, 0xBF, 0xD2, 0x5E, 0x8C, 0xD0, 0x36, 0x41, 0x41,
];

fn valid_scalar(k: &[u8; 32]) -> bool {
    k.iter().any(|&b| b != 0) && k.as_slice() < ORDER.as_slice()
}

const CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// The human-readable part "nsec", expanded for the checksum.
const NSEC_HRP: [u8; 9] = [3, 3, 3, 3, 0, 14, 19, 5, 3];

fn polymod(values: &[u8]) -> u32 {
    const GEN: [u32; 5] = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
    let mut chk: u32 = 1;
    for &v in values {
        let top = chk >> 25;
        chk = ((chk & 0x1ff_ffff) << 5) ^ u32::from(v);
        for (i, g) in GEN.iter().enumerate() {
            if (top >> i) & 1 == 1 {
                chk ^= g;
            }
        }
    }
    chk
}

/// NIP-19 `nsec` decode: lowercase bech32 (not bech32m), checksum checked,
/// exactly 32 data bytes. Anything nostr-tools might read differently is `None`.
fn decode_nsec(s: &str) -> Option<[u8; 32]> {
    if s.len() > 5000
        || !s
            .bytes()
            .all(|b| (33..=126).contains(&b) && !b.is_ascii_uppercase())
    {
        return None;
    }
    let data_part = s.strip_prefix("nsec1")?;
    if data_part.len() < 6 {
        return None;
    }
    let mut values = Vec::with_capacity(data_part.len());
    for c in data_part.bytes() {
        values.push(CHARSET.iter().position(|&x| x == c)? as u8);
    }
    let mut check = NSEC_HRP.to_vec();
    check.extend_from_slice(&values);
    if polymod(&check) != 1 {
        return None;
    }
    let words = &values[..values.len() - 6];
    // 5-bit words to bytes, no padding allowed beyond the final partial group.
    let mut acc: u32 = 0;
    let mut bits = 0;
    let mut out = Vec::with_capacity(32);
    for &w in words {
        acc = (acc << 5) | u32::from(w);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if bits >= 5 || (acc & ((1 << bits) - 1)) != 0 {
        return None;
    }
    out.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, body: &str) {
        std::fs::write(dir.join(IDENTITY_FILE), body).unwrap();
    }

    #[test]
    fn decodes_the_nsec_typescript_encodes() {
        let want: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
        assert_eq!(decode_nsec(super::super::testvec::NSEC_1_TO_32), Some(want));
        let t = tempfile::tempdir().unwrap();
        write(
            t.path(),
            &format!(
                "{{\n  \"nsec\": \" {} \"\n}}\n",
                super::super::testvec::NSEC_1_TO_32
            ),
        );
        assert_eq!(read_secret(t.path()), Some(want));
        let hex: String = want.iter().map(|b| format!("{b:02X}")).collect();
        write(t.path(), &format!("{{\"nsec\":\"{hex}\"}}"));
        assert_eq!(read_secret(t.path()), Some(want));
    }

    #[test]
    fn anything_typescript_would_not_take_is_none() {
        let good = super::super::testvec::NSEC_1_TO_32;
        let mut bad_sum = good.to_string();
        bad_sum.pop();
        bad_sum.push('q');
        let t = tempfile::tempdir().unwrap();
        assert_eq!(read_secret(t.path()), None, "missing file");
        for body in [
            "not json".to_string(),
            "{}".into(),
            "{\"nsec\":\"\"}".into(),
            "{\"nsec\":5}".into(),
            format!("{{\"nsec\":\"{bad_sum}\"}}"),
            format!("{{\"nsec\":\"{}\"}}", good.to_uppercase()),
            format!("{{\"nsec\":\"{}\"}}", "0".repeat(64)),
            format!("{{\"nsec\":\"{}\"}}", "f".repeat(64)),
            "{\"nsec\":\"abcd\"}".into(),
        ] {
            write(t.path(), &body);
            assert_eq!(read_secret(t.path()), None, "{body}");
        }
    }

    #[test]
    fn encodes_the_nsec_typescript_encodes() {
        let key: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
        assert_eq!(encode_nsec(&key), super::super::testvec::NSEC_1_TO_32);
        for _ in 0..200 {
            let k = generate_secret();
            assert_eq!(decode_secret(&encode_nsec(&k)), Some(k));
        }
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_missing_identity_is_created_once_and_locked_to_the_owner() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("p");
        let key = get_or_create(&dir).unwrap();
        let body = std::fs::read_to_string(dir.join(IDENTITY_FILE)).unwrap();
        assert_eq!(
            body,
            format!("{{\n  \"nsec\": \"{}\"\n}}\n", encode_nsec(&key))
        );
        assert_eq!(files(&dir), [IDENTITY_FILE], "no tempfile left behind");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(dir.join(IDENTITY_FILE)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(get_or_create(&dir).unwrap(), key);
        let after = std::fs::read_to_string(dir.join(IDENTITY_FILE)).unwrap();
        assert_eq!(after, body);
    }

    #[test]
    fn the_legacy_phantomchat_nsec_moves_in_and_identity_json_wins() {
        let legacy: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
        let t = tempfile::tempdir().unwrap();
        let chat = format!("{{\"nsec\":\"{}\",\"relays\":[]}}", encode_nsec(&legacy));
        std::fs::write(t.path().join(LEGACY_PHANTOMCHAT_FILE), &chat).unwrap();
        assert_eq!(get_or_create(t.path()).unwrap(), legacy);
        assert_eq!(read_secret(t.path()), Some(legacy));
        let kept = std::fs::read_to_string(t.path().join(LEGACY_PHANTOMCHAT_FILE)).unwrap();
        assert_eq!(kept, chat, "the channel keeps its copy");

        let own = generate_secret();
        write(t.path(), &format!("{{\"nsec\":\"{}\"}}", encode_nsec(&own)));
        assert_eq!(get_or_create(t.path()).unwrap(), own);
    }

    #[test]
    fn concurrent_first_use_converges_on_one_key() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("p");
        let start = std::sync::Barrier::new(12);
        let keys: Vec<_> = std::thread::scope(|s| {
            let racers: Vec<_> = (0..12)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        get_or_create(&dir).unwrap()
                    })
                })
                .collect();
            racers.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let stored = read_secret(&dir).unwrap();
        assert!(keys.iter().all(|k| *k == stored));
        assert_eq!(files(&dir), [IDENTITY_FILE]);
    }

    #[test]
    fn an_existing_identity_is_never_overwritten() {
        let t = tempfile::tempdir().unwrap();
        let first = encode_nsec(&generate_secret());
        let second = encode_nsec(&generate_secret());
        assert_eq!(create_if_absent(t.path(), &first).unwrap(), first);
        assert_eq!(create_if_absent(t.path(), &second).unwrap(), first);
        // Present but unusable: an error, and the bytes stay as they were.
        for body in [
            "{ this is not json",
            "",
            "{\"nsec\":\"\"}",
            "{\"nsec\":\"abcd\"}",
        ] {
            write(t.path(), body);
            assert!(get_or_create(t.path()).is_err(), "{body}");
            let after = std::fs::read_to_string(t.path().join(IDENTITY_FILE)).unwrap();
            assert_eq!(after, body);
            assert_eq!(files(t.path()), [IDENTITY_FILE]);
        }
    }
}
