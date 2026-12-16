//! Display escaping for paths and names a caller may render.
//!
//! Everything read from an image or a sidecar is untrusted: a hostile file
//! name must not be able to inject terminal escape sequences into a note,
//! a report or a warning. The escaping lives in one place so every layer
//! renders those bytes the same way.

/// Escapes the control characters of a walked path for display, so a
/// hostile name cannot inject terminal escape sequences into notes and
/// reports. Printable characters — including Unicode — are kept as-is.
pub fn escape_display(path: &str) -> String {
    path.chars()
        .map(|c| {
            if c.is_control() {
                format!("\\x{:02x}", c as u32)
            } else {
                c.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(escape_display("a\u{1b}[2Jb"), "a\\x1b[2Jb");
        assert_eq!(escape_display("pl\u{00e1}in.txt"), "pl\u{00e1}in.txt");
        assert_eq!(escape_display("line\u{85}break"), "line\\x85break");
    }
}
