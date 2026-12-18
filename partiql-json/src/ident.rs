//! Java's identifier predicates, which Jackson uses to find the end of a word that isn't `true`, `false` or
//! `null`. Jackson tests one UTF-16 unit at a time, so a character outside the BMP is in neither set.

use crate::java_ident::{JAVA_IDENT_PART, JAVA_IDENT_START};

fn in_ranges(ranges: &[(u16, u16)], c: char) -> bool {
    let Ok(u) = u16::try_from(u32::from(c)) else {
        return false;
    };
    let i = ranges.partition_point(|&(lo, _)| lo <= u);
    i.checked_sub(1)
        .and_then(|j| ranges.get(j))
        .is_some_and(|&(_, hi)| hi >= u)
}

/// `Character.isJavaIdentifierStart`, for one UTF-16 unit.
pub(crate) fn is_start(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphabetic() || c == '$' || c == '_';
    }
    in_ranges(JAVA_IDENT_START, c)
}

/// `Character.isJavaIdentifierPart`, for one UTF-16 unit. It includes the controls Java calls identifier-ignorable.
pub(crate) fn is_part(c: char) -> bool {
    if c.is_ascii() {
        let b = c as u8;
        return b.is_ascii_alphanumeric()
            || b == b'$'
            || b == b'_'
            || b <= 0x08
            || (0x0E..=0x1B).contains(&b)
            || b == 0x7F;
    }
    in_ranges(JAVA_IDENT_PART, c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_matches_the_tables() {
        for b in 0u8..0x80 {
            let c = char::from(b);
            assert_eq!(is_start(c), in_ranges(JAVA_IDENT_START, c), "start {b:#x}");
            assert_eq!(is_part(c), in_ranges(JAVA_IDENT_PART, c), "part {b:#x}");
        }
    }

    #[test]
    fn some_known_characters() {
        assert!(is_start('\u{e9}'));
        assert!(
            is_start('\u{20ac}'),
            "a currency symbol starts an identifier"
        );
        assert!(!is_start('\u{660}'));
        assert!(is_part('\u{660}'));
        assert!(is_part('\u{200d}'));
        assert!(is_part('\u{feff}'));
        assert!(!is_start('\u{feff}'));
        assert!(!is_part('\u{a0}'));
        assert!(
            !is_part('\u{1d400}'),
            "outside the BMP is never part of a word"
        );
    }
}
