//! Display names chosen by people who are not the owner (knocks, device names): one line, no
//! control or bidi characters (SPEC §10.4), so a name cannot fake a second line, reorder the
//! text around it or hide in the UI.

/// Longest name, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// Bidi controls: embeddings, overrides, isolates and marks.
fn bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Invisible formatting that can make two names look alike.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' | '\u{200B}'..='\u{200D}' | '\u{2028}' | '\u{2029}' | '\u{2060}' | '\u{FEFF}'
    )
}

/// The trimmed name, or why it is refused.
pub fn validate_name(name: &str) -> Result<String, &'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Err("a name is required");
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err("a name is at most 64 characters");
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("a name is one line without control characters");
    }
    if name.chars().any(|c| bidi(c) || invisible(c)) {
        return Err("a name may not contain bidi or invisible formatting characters");
    }
    Ok(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_one_plain_line() {
        assert_eq!(validate_name("  Ana Lima ").unwrap(), "Ana Lima");
        assert_eq!(validate_name("Zoë 🙂").unwrap(), "Zoë 🙂");
        for bad in [
            "",
            "   ",
            "two\nlines",
            "tab\there",
            "evil\u{202E}txt.exe",
            "iso\u{2066}late",
            "zero\u{200B}width",
            "esc\u{1b}[31m",
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_name(&"a".repeat(65)).is_err());
        assert!(validate_name(&"a".repeat(64)).is_ok());
    }
}
