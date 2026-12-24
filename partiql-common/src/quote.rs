//! Names in messages.

/// The longest name, in characters, that [`quoted_name`] quotes whole.
pub const MAX_QUOTED_NAME_CHARS: usize = 200;

/// `name` for a message: as a quoted identifier, in double quotes with an embedded one doubled,
/// so it cannot end the quote. Control and other special characters are escaped, so a quoted
/// name cannot write terminal escapes. A name longer than [`MAX_QUOTED_NAME_CHARS`] is cut and
/// marked with `...`, so a message has a bounded size however long the name or however many
/// messages repeat it.
#[must_use]
pub fn quoted_name(name: &str) -> String {
    let mut out = String::from("\"");
    for c in name.chars().take(MAX_QUOTED_NAME_CHARS) {
        match c {
            '"' => out.push_str("\"\""),
            // An identifier has no escapes, so these stay as written
            '\'' | '\\' => out.push(c),
            _ => out.extend(c.escape_debug()),
        }
    }
    out.push('"');
    if name.chars().nth(MAX_QUOTED_NAME_CHARS).is_some() {
        out.push_str("...");
    }
    out
}
