//! Names in messages.

/// The longest name, in characters, that [`quoted_name`] quotes whole.
pub const MAX_QUOTED_NAME_CHARS: usize = 200;

/// `name` for a message: in backticks, with control and other special characters escaped, so a
/// quoted name cannot write terminal escapes, and a backtick doubled, so it cannot end the
/// quote. A name longer than [`MAX_QUOTED_NAME_CHARS`] is cut and marked with `...`, so a
/// message has a bounded size however long the name or however many messages repeat it.
#[must_use]
pub fn quoted_name(name: &str) -> String {
    let mut out = String::from("`");
    for c in name.chars().take(MAX_QUOTED_NAME_CHARS) {
        if c == '`' {
            out.push_str("``");
        } else {
            out.extend(c.escape_debug());
        }
    }
    out.push('`');
    if name.chars().nth(MAX_QUOTED_NAME_CHARS).is_some() {
        out.push_str("...");
    }
    out
}
