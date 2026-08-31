//! Deterministic base62 encoding of a Postgres BIGSERIAL id.
//!
//! This is the core of LinkPulse's collision-free short-code generation:
//! the id comes from an atomic Postgres sequence (`nextval`), so two
//! concurrent link creations can never be handed the same id. Base62
//! encoding is a pure, deterministic, invertible function of that id --
//! encoding never "collides" for two different ids, and it never needs a
//! retry loop. Compare this to the common "generate a random 7-char code,
//! insert, catch the unique-violation, retry" approach: that approach's
//! collision probability grows with the number of existing codes and the
//! retry loop adds latency and code-path complexity under load. Here,
//! uniqueness is a mathematical property of the encoding plus the
//! uniqueness of the sequence -- not a probabilistic bet.

const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
const BASE: i64 = 62;

/// Encode a positive i64 (a links.id value) as a base62 string.
pub fn encode(mut id: i64) -> String {
    if id == 0 {
        return "0".to_string();
    }
    assert!(id > 0, "link ids must be positive");
    let mut buf = Vec::new();
    while id > 0 {
        let rem = (id % BASE) as usize;
        buf.push(ALPHABET[rem]);
        id /= BASE;
    }
    buf.reverse();
    String::from_utf8(buf).expect("base62 alphabet is ASCII")
}

/// Decode a base62 string back into an i64. Used for validation of custom
/// aliases (we reject aliases that happen to decode to a value that would
/// collide with a future sequence-generated code is NOT necessary here --
/// aliases and sequence codes share the same `code` column with a UNIQUE
/// constraint, so Postgres itself is the final arbiter of collisions for
/// custom aliases; this function exists mainly for round-trip tests).
#[allow(dead_code)]
pub fn decode(s: &str) -> Option<i64> {
    let mut n: i64 = 0;
    for c in s.bytes() {
        let digit = ALPHABET.iter().position(|&a| a == c)? as i64;
        n = n.checked_mul(BASE)?.checked_add(digit)?;
    }
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_known_values() {
        assert_eq!(encode(0), "0");
        assert_eq!(encode(1), "1");
        assert_eq!(encode(61), "Z");
        assert_eq!(encode(62), "10");
    }

    #[test]
    fn round_trips() {
        for id in [1i64, 7, 61, 62, 12345, 999_999_999, 61_474_649_209] {
            let s = encode(id);
            assert_eq!(decode(&s), Some(id), "round trip failed for {id}");
        }
    }

    #[test]
    fn is_injective_over_a_range() {
        // Different ids must never produce the same code -- this is the
        // property the whole collision-free design leans on.
        let mut seen = std::collections::HashSet::new();
        for id in 1..20_000i64 {
            let code = encode(id);
            assert!(seen.insert(code), "duplicate code produced for id {id}");
        }
    }
}
