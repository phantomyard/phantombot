//! The numbers today's app makes from keys and ids, and the place of a message
//! in its read positions (`app/behaviour/sync-format.md`, section 4).
use sha2::{Digest, Sha256};

const RANGE: u64 = 9_000_000_000_000_000;

/// The first 8 bytes of SHA-256, as a big-endian number.
fn hash(bytes: &[u8]) -> u64 {
    let digest = Sha256::digest(bytes);
    digest[..8]
        .iter()
        .fold(0, |n, byte| n << 8 | u64::from(*byte))
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digits: Option<Vec<u8>> = text
        .chars()
        .map(|c| c.to_digit(16).map(|d| d as u8))
        .collect();
    let pairs = digits.filter(|d| d.len() % 2 == 0)?;
    Some(pairs.chunks(2).map(|d| d[0] << 4 | d[1]).collect())
}

/// Today's app keeps numbers as 64-bit floats, which skip some above 2^53.
fn as_float_keeps_it(number: u64) -> i64 {
    number as f64 as i64
}

/// `None` when `pubkey` is not a public key in hex.
pub fn person_number(pubkey: &str) -> Option<i64> {
    let key = from_hex(pubkey).filter(|key| key.len() == 32)?;
    Some(as_float_keeps_it(
        1_000_000_000_000_000 + hash(&key) % RANGE,
    ))
}

/// `None` when `id` is no group id, neither of today's shape nor an old-style one.
pub fn group_number(id: &str, task: bool) -> Option<i64> {
    let id = from_hex(id)?;
    let hashed = match id.len() {
        48 => &id[..],
        16 => &id[..8],
        _ => return None,
    };
    let start = if task { 12 } else { 2 } * 1_000_000_000_000_000;
    Some(-as_float_keeps_it(start + hash(hashed) % RANGE))
}

/// The place of a message in its chat, to compare with a read position.
/// `ms` is the message's `ms` label in a direct chat; `None` without one and for
/// every message in a group or task.
pub fn message_position(seconds: u64, ms: Option<u64>, id: &str) -> i64 {
    // The mark for "contact added" has a position too, and its id is no hex.
    let id = hash(&from_hex(id).unwrap_or_else(|| id.as_bytes().to_vec()));
    let within = match ms {
        Some(ms) => ms % 1000 * 1000 + id % 1000,
        None => id % 1_000_000,
    };
    // A date from a stranger can be any number.
    let position = seconds.saturating_mul(1_000_000).saturating_add(within);
    i64::try_from(position).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_arch = "wasm32")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn a_message_has_its_place_by_time_and_then_by_id() {
        let id = "00".repeat(32);
        // SHA-256 of 32 zero bytes starts with 66687aadf862bd77.
        assert_eq!(hash(&[0; 32]), 0x6668_7aad_f862_bd77);
        assert_eq!(message_position(7, Some(12), &id), 7_012_175);
        assert_eq!(message_position(7, None, &id), 7_709_175);
        assert_eq!(message_position(u64::MAX, Some(1), &id), i64::MAX);
    }

    #[test]
    fn only_keys_and_group_ids_have_a_number() {
        assert_eq!(person_number("c58e"), None);
        assert_eq!(person_number(&"é".repeat(32)), None);
        assert_eq!(group_number(&"0".repeat(64), false), None);
    }

    #[test]
    fn large_numbers_are_the_ones_a_float_can_hold() {
        assert_eq!(as_float_keeps_it((1 << 53) + 1), 1 << 53);
        assert_eq!(as_float_keeps_it((1 << 53) + 3), (1 << 53) + 4);
    }
}
