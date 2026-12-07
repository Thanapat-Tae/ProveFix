//! ProveFix: deterministic differential verification of AI-generated code changes.

pub mod cli;
pub mod diff;
pub mod integrity;
pub mod report;
pub mod run;

/// `text` made safe to print to a terminal: control characters other than newline (escape sequences,
/// carriage returns, ...) and bidirectional formatting characters are shown as `\u{..}` escapes. Reports
/// quote untrusted text (test source, compiler and build-script output), which must not drive the terminal.
pub(crate) fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let bidi = matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        if (c.is_control() && c != '\n') || bidi {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn printable_escapes_terminal_controls() {
        assert_eq!(
            super::printable("a\u{1b}[2K\rb\n\tc\u{9b}d\u{202e}e"),
            r"a\u{1b}[2K\u{d}b".to_owned() + "\n" + r"\u{9}c\u{9b}d\u{202e}e"
        );
        assert_eq!(super::printable(r"plain C:\path ✓"), r"plain C:\path ✓");
    }
}
