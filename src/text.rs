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
    let text = without_escapes(text);
    let text = text.trim();
    if text.is_empty() {
        return "(no output)".to_string();
    }
    ellipsize(text, max_chars)
}

/// `text` without the terminal escape sequences a program colours its
/// output with when it thinks it writes to a terminal: in a message they are
/// noise like `[91m`, not colour. Control sequences (`ESC [ … final`),
/// operating system commands (`ESC ] … BEL` or `ESC ] … ESC \`) and other
/// two-character escapes are all dropped.
pub fn without_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(ch) = chars.next() {
                    if ch == '\x07' {
                        break;
                    }
                    if ch == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The first line of `text` as an [`excerpt`], for a message that has one
/// line to say it in.
pub fn first_line(text: &str, max_chars: usize) -> String {
    excerpt(text.trim().lines().next().unwrap_or_default(), max_chars)
}

/// The byte ranges of `text` where `query` is, not overlapping. Without
/// `match_case` both are compared in lower case, which can change a
/// character's length: each range is of the characters in `text` itself.
///
/// A match with no width has no range of `text` to give back, and is left out.
/// That is what an empty `query` asks for — every byte matches zero characters
/// of it — and a find bar is empty as often as not, while the user deletes what
/// they typed.
pub fn occurrences(text: &str, query: &str, match_case: bool) -> Vec<std::ops::Range<usize>> {
    if match_case {
        return text
            .match_indices(query)
            .filter(|(_, hit)| !hit.is_empty())
            .map(|(at, hit)| at..at + hit.len())
            .collect();
    }
    let query = query.to_lowercase();
    // `text` in lower case, and for each of its bytes the character of
    // `text` it came from, by where that starts and ends.
    let mut lower = String::with_capacity(text.len());
    let mut from = Vec::with_capacity(text.len());
    for (at, c) in text.char_indices() {
        let before = lower.len();
        lower.extend(c.to_lowercase());
        from.resize(lower.len(), (at, at + c.len_utf8()));
        debug_assert!(lower.len() > before);
    }
    lower
        .match_indices(&query)
        .filter(|(_, hit)| !hit.is_empty())
        .map(|(at, hit)| from[at].0..from[at + hit.len() - 1].1)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What opencode printed for a model it doesn't know, as a planner
    /// error quotes it.
    #[test]
    fn an_excerpt_drops_terminal_colours() {
        assert_eq!(
            excerpt(
                "\x1b[91m\x1b[1mError: \x1b[0mInvalid model reference: haiku\n",
                200
            ),
            "Error: Invalid model reference: haiku"
        );
        assert_eq!(without_escapes("a\x1b]0;title\x07b\x1b]8;;x\x1b\\c"), "abc");
        assert_eq!(without_escapes("plain [91m text"), "plain [91m text");
    }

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
