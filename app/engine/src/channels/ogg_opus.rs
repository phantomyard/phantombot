//! Voice-note metadata derived from an Ogg/Opus stream
//! (`src/channels/phantomchat/oggOpusDuration.ts`).
//!
//! Opus granule positions run on a fixed 48 kHz clock (RFC 7845 §4),
//! independent of the originally-encoded sample rate. The total decoded sample
//! count is the granule position of the LAST Ogg page; subtracting the
//! pre-skip declared in the OpusHead identification header gives the audible
//! sample count. Duration = audibleSamples / 48000.
//!
//! The waveform envelope approximates per-instant loudness from Opus packet
//! sizes: at constant bitrate the encoder spends more bytes on busy speech and
//! fewer on near-silence, so the lacing values in the Ogg segment table track
//! the speech rhythm closely enough for a visual hint — a cheap container walk,
//! no audio decode. The result is resampled to `bars` buckets, normalised to
//! the 5-bit 0–31 range, and packed the way the PWA's `decodeWaveform` reads
//! it back.

/// "OggS" capture pattern, big-endian.
const OGGS: u32 = 0x4f67_6753;
/// -1 → no packet completed on this page.
const GRANULE_NONE: u64 = u64::MAX;

fn read_u32_be(buf: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]])
}

fn read_u64_le(buf: &[u8], i: usize) -> u64 {
    u64::from_le_bytes([
        buf[i],
        buf[i + 1],
        buf[i + 2],
        buf[i + 3],
        buf[i + 4],
        buf[i + 5],
        buf[i + 6],
        buf[i + 7],
    ])
}

fn find_bytes(buf: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || buf.len() < needle.len() {
        return None;
    }
    buf.windows(needle.len()).position(|w| w == needle)
}

/// `Math.round`: nearest integer, halves toward +∞.
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// `oggOpusDurationSeconds`: playback length in whole seconds, or 0 for
/// anything that is not a parseable Ogg/Opus stream.
pub fn ogg_opus_duration_seconds(buf: &[u8]) -> i64 {
    // Pre-skip: little-endian u16 at OpusHead + 10
    // (magic[8] + version[1] + channelCount[1] = offset 10).
    let mut pre_skip: i64 = 0;
    if let Some(head_idx) = find_bytes(buf, b"OpusHead") {
        if head_idx + 12 <= buf.len() {
            pre_skip = i64::from(u16::from_le_bytes([buf[head_idx + 10], buf[head_idx + 11]]));
        }
    }

    // Walk Ogg pages to find the last valid granule position.
    let mut last_granule: f64 = -1.0;
    let mut i = 0usize;
    while i + 27 <= buf.len() {
        if read_u32_be(buf, i) == OGGS {
            let granule = read_u64_le(buf, i + 6);
            let seg_count = usize::from(buf[i + 26]);
            let header_end = i + 27 + seg_count;
            if header_end > buf.len() {
                break;
            }
            let mut payload = 0usize;
            for s in 0..seg_count {
                payload += usize::from(buf[i + 27 + s]);
            }
            if granule != GRANULE_NONE {
                last_granule = granule as f64;
            }
            i = header_end + payload;
        } else {
            i += 1;
        }
    }

    if last_granule < 0.0 {
        return 0;
    }
    let samples = (last_granule - pre_skip as f64).max(0.0);
    if samples == 0.0 {
        return 0;
    }
    // Voice-note duration is conventionally whole seconds; never round a
    // non-empty clip down to 0.
    js_round(samples / 48000.0).max(1.0) as i64
}

/// Pack 5-bit amplitude values (0–31) into the little-endian bit layout
/// Telegram's waveform decoder expects: value `i` occupies the 5 bits starting
/// at bit position `i*5`, low bits first, spilling into the next byte when it
/// straddles a boundary.
fn pack_waveform_5bit(values: &[i64]) -> Vec<u8> {
    let mut out = vec![0u8; (values.len() * 5).div_ceil(8)];
    for (i, &value) in values.iter().enumerate() {
        let v = (value as u32) & 0x1f;
        let bit = i * 5;
        let idx = bit >> 3;
        let shift = bit & 7;
        out[idx] |= ((v << shift) & 0xff) as u8;
        if shift > 3 && idx + 1 < out.len() {
            out[idx + 1] |= (v >> (8 - shift)) as u8;
        }
    }
    out
}

/// Standard RFC 4648 base64 with padding, as `Buffer.toString("base64")`.
fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(ALPHABET[(b0 >> 2) as usize] as char);
        out.push(ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// `oggOpusWaveformBase64`: a Telegram-style 5-bit waveform envelope for the
/// voice-note metadata `waveform` field, base64-encoded. `""` for anything
/// that is not a parseable Ogg/Opus stream.
pub fn ogg_opus_waveform_base64(buf: &[u8], bars: usize) -> String {
    let mut sizes: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i + 27 <= buf.len() {
        if read_u32_be(buf, i) == OGGS {
            let seg_count = usize::from(buf[i + 26]);
            let header_end = i + 27 + seg_count;
            if header_end > buf.len() {
                break;
            }
            let mut payload = 0usize;
            for s in 0..seg_count {
                let lace = usize::from(buf[i + 27 + s]);
                // 255 is a lacing continuation marker (packet > 255 bytes), not
                // an independent amplitude — skip so it doesn't spike the
                // envelope.
                if lace != 255 {
                    sizes.push(lace);
                }
                payload += lace;
            }
            i = header_end + payload;
        } else {
            i += 1;
        }
    }

    // Drop the two non-audio header packets (OpusHead, OpusTags) — each is the
    // sole segment of its own page, so they're the first two lacing values.
    let audio: &[usize] = sizes.get(2..).unwrap_or(&[]);
    if audio.is_empty() {
        return String::new();
    }

    // Resample to `bars` buckets by nearest-neighbour so every bar is filled
    // even for short clips.
    let mut buckets = vec![0usize; bars];
    for (b, bucket) in buckets.iter_mut().enumerate() {
        let idx = (b * audio.len() / bars).min(audio.len() - 1);
        *bucket = audio[idx];
    }

    let max = buckets.iter().copied().max().unwrap_or(0);
    if max == 0 {
        return String::new();
    }
    let values: Vec<i64> = buckets
        .iter()
        .map(|&v| js_round((v as f64 / max as f64) * 31.0) as i64)
        .collect();
    base64_encode(&pack_waveform_5bit(&values))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build one Ogg page. Each segment payload must be < 255 bytes.
    fn ogg_page(granule: u64, header_type: u8, segments: &[Vec<u8>]) -> Vec<u8> {
        let mut page = vec![0u8; 27];
        page[0..4].copy_from_slice(b"OggS");
        page[4] = 0;
        page[5] = header_type;
        page[6..14].copy_from_slice(&granule.to_le_bytes());
        page[26] = segments.len() as u8;
        page.extend(segments.iter().map(|s| s.len() as u8));
        for s in segments {
            page.extend_from_slice(s);
        }
        page
    }

    /// OpusHead identification packet with the given pre-skip.
    fn opus_head(pre_skip: u16) -> Vec<u8> {
        let mut head = vec![0u8; 19];
        head[0..8].copy_from_slice(b"OpusHead");
        head[8] = 1;
        head[9] = 1;
        head[10..12].copy_from_slice(&pre_skip.to_le_bytes());
        head[12..16].copy_from_slice(&48000u32.to_le_bytes());
        head
    }

    fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for p in parts {
            out.extend_from_slice(p);
        }
        out
    }

    /// Mirror of the PWA's `decodeWaveform`.
    fn decode_waveform(bytes: &[u8]) -> Vec<i64> {
        let value_count = (bytes.len() * 8) / 5;
        (0..value_count)
            .map(|i| {
                let byte_index = (i * 5) / 8;
                let bit_shift = (i * 5) % 8;
                let lo = i64::from(*bytes.get(byte_index).unwrap_or(&0));
                let hi = i64::from(*bytes.get(byte_index + 1).unwrap_or(&0));
                ((lo | (hi << 8)) >> bit_shift) & 0x1f
            })
            .collect()
    }

    fn base64_decode(s: &str) -> Vec<u8> {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        let mut acc = 0u32;
        let mut bits = 0u32;
        for c in s.bytes() {
            if c == b'=' {
                break;
            }
            let v = ALPHABET.iter().position(|&x| x == c).unwrap() as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        out
    }

    #[test]
    fn derives_duration_from_last_granule_minus_preskip() {
        let pre_skip = 312u16;
        let head = ogg_page(0, 0x02, &[opus_head(pre_skip)]);
        let last = ogg_page(
            3 * 48000 + i64::from(pre_skip) as u64,
            0x04,
            &[vec![1u8; 10]],
        );
        assert_eq!(ogg_opus_duration_seconds(&concat(&[head, last])), 3);
    }

    #[test]
    fn rounds_to_nearest_whole_second() {
        let head = ogg_page(0, 0x02, &[opus_head(0)]);
        // 2.7s -> rounds to 3
        let last = ogg_page(js_round(2.7 * 48000.0) as u64, 0x04, &[vec![9u8; 5]]);
        assert_eq!(ogg_opus_duration_seconds(&concat(&[head, last])), 3);
    }

    #[test]
    fn never_rounds_a_non_empty_clip_down_to_zero() {
        let head = ogg_page(0, 0x02, &[opus_head(0)]);
        // 0.2s -> Math.round would give 0; clamped to 1.
        let last = ogg_page(js_round(0.2 * 48000.0) as u64, 0x04, &[vec![7u8; 3]]);
        assert_eq!(ogg_opus_duration_seconds(&concat(&[head, last])), 1);
    }

    #[test]
    fn ignores_minus_one_granule_pages() {
        let head = ogg_page(0, 0x02, &[opus_head(0)]);
        let real = ogg_page(48000, 0x00, &[vec![2u8; 8]]);
        let no_packet = ogg_page(GRANULE_NONE, 0x00, &[vec![3u8; 4]]);
        assert_eq!(
            ogg_opus_duration_seconds(&concat(&[head, real, no_packet])),
            1
        );
    }

    #[test]
    fn returns_zero_for_non_ogg_input() {
        assert_eq!(ogg_opus_duration_seconds(b"not an ogg stream at all"), 0);
        assert_eq!(ogg_opus_duration_seconds(&[]), 0);
    }

    #[test]
    fn waveform_is_empty_for_non_ogg_input() {
        assert_eq!(ogg_opus_waveform_base64(b"nope", 100), "");
        assert_eq!(ogg_opus_waveform_base64(&[], 100), "");
    }

    #[test]
    fn waveform_tracks_packet_sizes() {
        let head = ogg_page(0, 0x02, &[opus_head(0)]);
        let tags = ogg_page(0, 0x00, &[vec![0u8; 8]]);
        let audio = ogg_page(
            48000,
            0x04,
            &[vec![1u8; 10], vec![1u8; 200], vec![1u8; 10], vec![1u8; 200]],
        );
        let b64 = ogg_opus_waveform_base64(&concat(&[head, tags, audio]), 4);
        assert!(!b64.is_empty());
        let values = decode_waveform(&base64_decode(&b64));
        // quiet, loud, quiet, loud: 200 -> 31; 10/200*31 ≈ 1.55 -> 2.
        assert_eq!(&values[..4], &[2, 31, 2, 31]);
    }

    #[test]
    fn default_100_bars_pack_into_63_bytes() {
        let head = ogg_page(0, 0x02, &[opus_head(0)]);
        let tags = ogg_page(0, 0x00, &[vec![0u8; 8]]);
        let segs: Vec<Vec<u8>> = (0..20).map(|i| vec![1u8; 20 + i * 5]).collect();
        let audio = ogg_page(48000, 0x04, &segs);
        let b64 = ogg_opus_waveform_base64(&concat(&[head, tags, audio]), 100);
        let bytes = base64_decode(&b64);
        assert_eq!(bytes.len(), (100 * 5usize).div_ceil(8));
        let values = decode_waveform(&bytes);
        assert_eq!(values.iter().copied().max(), Some(31));
    }
}
