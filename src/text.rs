//! Shortening text for places that have room for only so much of it.

/// `text` cut to at most `max_chars` characters, an ellipsis standing in
/// for what was cut — so the result, ellipsis included, is never longer
/// than `max_chars`. Whitespace left in front of the ellipsis is dropped.
pub fn ellipsize(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

/// `text` trimmed and shortened to `max_chars`, for quoting what a program
/// said in a message. `(no output)` when there is nothing to show, so an
/// error never ends in a bare colon.
pub fn excerpt(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "(no output)".to_string();
    }
    ellipsize(text, max_chars)
}

/// The first line of `text` as an [`excerpt`], for a message that has one
/// line to say it in.
pub fn first_line(text: &str, max_chars: usize) -> String {
    excerpt(text.trim().lines().next().unwrap_or_default(), max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ellipsizing_keeps_whole_characters() {
        assert_eq!(ellipsize("short", 10), "short");
        assert_eq!(ellipsize("exactly-10", 10), "exactly-10");
        assert_eq!(ellipsize("a-very-long-preset-name", 10), "a-very-lo…");
        // Characters, not bytes: never cuts one in half.
        assert_eq!(ellipsize("äöüßäöüßäöüß", 5), "äöüß…");
        // No dangling space before the ellipsis.
        assert_eq!(ellipsize("word morewords", 6), "word…");
    }

    #[test]
    fn a_first_line_is_one_line() {
        assert_eq!(first_line("  error: x\nmore\n", 80), "error: x");
        assert_eq!(first_line("\n\n", 80), "(no output)");
        assert_eq!(first_line("abcdef", 4), "abc…");
    }
}
