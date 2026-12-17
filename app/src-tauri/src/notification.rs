//! Shape checks for the PWA notification shim's ids (see api.js).

/// The shim posts every notification under `pyai-<base36 time>-<seq>`. The
/// id becomes a Notification Center identifier, so anything else is refused.
pub fn valid_id(id: &str) -> bool {
    id.len() <= 64
        && id.strip_prefix("pyai-").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::valid_id;

    #[test]
    fn accepts_shim_ids_only() {
        assert!(valid_id("pyai-mabc12-1"));
        assert!(valid_id("pyai-0-12345"));
        assert!(!valid_id(""));
        assert!(!valid_id("pyai-"));
        assert!(!valid_id("other-1"));
        assert!(!valid_id("pyai-ABC"));
        assert!(!valid_id("pyai-a b"));
        assert!(!valid_id("pyai-../x"));
        assert!(!valid_id(&format!("pyai-{}", "a".repeat(60))));
    }
}
