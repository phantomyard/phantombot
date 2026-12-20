//! The read side of `lib/personaIdentity.ts`: the persona's secret key from
//! `<personaDir>/identity.json`, READ ONLY.
//!
//! identity.json is the one file whose loss makes every secret unrecoverable,
//! so Rust never writes, migrates (from `phantomchat.json`) or generates it.
//! Whenever TypeScript would do any of that, or would refuse the key, this
//! returns `None` and the command goes to TypeScript.

use std::path::Path;

pub const IDENTITY_FILE: &str = "identity.json";

/// `readNsecFromJson` + `identityFromNsec`: a trimmed, non-empty string `nsec`
/// that decodes (bech32 `nsec1…` or 64 hex digits) to a valid secp256k1 secret.
pub fn read_secret(persona_dir: &Path) -> Option<[u8; 32]> {
    let raw = std::fs::read_to_string(persona_dir.join(IDENTITY_FILE)).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let nsec = crate::js::trim(parsed.get("nsec")?.as_str()?);
    if nsec.is_empty() {
        return None;
    }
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
    let mut check = vec![3u8, 3, 3, 3, 0, 14, 19, 5, 3]; // hrp "nsec" expanded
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
}
