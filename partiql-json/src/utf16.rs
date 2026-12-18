//! Counting UTF-16 code units in UTF-8, without decoding.

/// The UTF-16 length of `s`: its bytes, minus the continuation bytes, plus one for each 4-byte lead.
pub(crate) fn units(s: &[u8]) -> usize {
    s.iter()
        .map(|&b| usize::from(b & 0xC0 != 0x80) + usize::from(b >= 0xF0))
        .sum()
}

/// Whether `s` is longer than `max` UTF-16 code units. One unit takes 1 to 3 bytes, so most lengths need no count.
pub(crate) fn longer_than(s: &[u8], max: usize) -> bool {
    if s.len() <= max {
        return false;
    }
    if s.len() > max.saturating_mul(3) {
        return true;
    }
    units(s) > max
}

/// The UTF-16 unit width of the UTF-8 character that starts with `lead`: 2 for a 4-byte character, 0 for a
/// continuation byte, and 1 otherwise.
#[inline]
pub(crate) fn lead_units(lead: u8) -> usize {
    usize::from(lead & 0xC0 != 0x80) + usize::from(lead >= 0xF0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_units() {
        assert_eq!(units(b""), 0);
        assert_eq!(units("a".as_bytes()), 1);
        assert_eq!(units("\u{e9}".as_bytes()), 1);
        assert_eq!(units("\u{20ac}".as_bytes()), 1);
        assert_eq!(units("\u{1f600}".as_bytes()), 2);
        assert_eq!(units("a\u{e9}\u{20ac}\u{1f600}".as_bytes()), 5);
    }

    #[test]
    fn longer_than_uses_the_shortcuts() {
        assert!(!longer_than(b"abc", 3));
        assert!(longer_than(b"abcd", 3));
        assert!(!longer_than("\u{20ac}\u{20ac}".as_bytes(), 2));
        assert!(longer_than("\u{1f600}".as_bytes(), 1));
        assert!(longer_than(&[b'a'; 10], 3));
    }
}
