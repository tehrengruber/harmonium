//! Reading bash syntax in text, without running bash: finding where a
//! `${…}` or `$(…)` ends, renaming a variable's references, and splicing a
//! value into a command.
//!
//! Values and commands are evaluated by bash itself (see `launch`). What is
//! here is only for the few places that have to look at the text first:
//! renaming a variable everywhere it is written, putting a parent preset's
//! command into its child's, and migrating values saved before they were
//! bash assignments. One copy of each rule, so two callers cannot read the
//! same text two ways.

/// Whether `c` can be part of a variable name.
fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Where the `}` closing a `${` is, as an offset into `rest`, the text after
/// the `${`. A `${…}` nested in a default is skipped over whole.
fn braces_end(rest: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut chars = rest.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '$' if chars.peek().is_some_and(|(_, next)| *next == '{') => {
                chars.next();
                depth += 1;
            }
            '}' if depth == 0 => return Some(at),
            '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The inside of a `${…}` that gives a default, as bash has it.
#[derive(Debug, PartialEq, Eq)]
struct Defaulted<'a> {
    name: &'a str,
    /// `NAME:-default` takes the default when `NAME` is unset or empty;
    /// `NAME-default` only when it is unset.
    empty_is_unset: bool,
    default: &'a str,
}

fn defaulted(inner: &str) -> Option<Defaulted<'_>> {
    let end = inner.find(|c: char| !is_name_char(c))?;
    let (name, rest) = inner.split_at(end);
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let (empty_is_unset, default) = match rest.strip_prefix(":-") {
        Some(default) => (true, default),
        None => (false, rest.strip_prefix('-')?),
    };
    Some(Defaulted {
        name,
        empty_is_unset,
        default,
    })
}

/// Where the `$(` opened immediately before `rest` is closed, as a byte
/// offset into `rest` — or `None` when it never is.
///
/// Quoting follows a shell. A single-quoted run ends only at the next
/// quote — a backslash in there is a backslash. Inside double quotes, and
/// outside quotes, a backslash escapes whatever follows. Parentheses are
/// counted, so a nested `$(…)` is part of this one, and a `)` inside quotes
/// is text.
pub fn substitution_end(rest: &str) -> Option<usize> {
    #[derive(Clone, Copy, PartialEq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut depth = 0usize;
    let mut quote = Quote::None;
    let mut chars = rest.char_indices();
    while let Some((index, c)) = chars.next() {
        match (quote, c) {
            (Quote::Single, '\'') => quote = Quote::None,
            (Quote::Single, _) => {}
            (Quote::Double, '\\') | (Quote::None, '\\') => {
                chars.next();
            }
            (Quote::Double, '"') => quote = Quote::None,
            (Quote::Double, _) => {}
            (Quote::None, '\'') => quote = Quote::Single,
            (Quote::None, '"') => quote = Quote::Double,
            (Quote::None, '(') => depth += 1,
            (Quote::None, ')') if depth == 0 => return Some(index),
            (Quote::None, ')') => depth -= 1,
            (Quote::None, _) => {}
        }
    }
    None
}

/// `text` with every `$old` and `${old…` in it naming `new` instead.
/// `$OLD_MORE` names something else and is left alone.
pub fn rename_var_refs(text: &str, old: &str, new: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at + 1]);
        rest = &rest[at + 1..];
        if let Some(tail) = rest.strip_prefix('$') {
            out.push('$');
            rest = tail;
            continue;
        }
        let braced = rest.starts_with('{');
        let name_start = usize::from(braced);
        let name_end = rest[name_start..]
            .find(|c: char| !is_name_char(c))
            .map_or(rest.len(), |end| name_start + end);
        if &rest[name_start..name_end] == old {
            if braced {
                out.push('{');
            }
            out.push_str(new);
            rest = &rest[name_end..];
        }
    }
    out.push_str(rest);
    out
}

/// `command` with every reference to the variable `name` replaced by `value`
/// as text, before bash reads the command — so a `value` of several words
/// contributes several words, and the quoting in it is read by bash as if it
/// had been typed there.
///
/// The one thing that substitutes anything, and only because its one caller
/// has nothing else to work with: a parent preset's command is not a
/// variable any process holds, so there is nothing for bash to read. Values
/// are resolved by bash, in `launch::resolve_env`, and never substituted by
/// hand.
///
/// A reference giving a default, `${NAME:-default}`, becomes the default
/// where bash would use it — `value` empty — and is otherwise `value` too.
/// `$$` is left alone: that is bash's process id, not a reference.
pub fn splice_var(command: &str, name: &str, value: &str) -> String {
    let braced = format!("${{{name}}}");
    let bare = format!("${name}");
    let mut out = String::with_capacity(command.len());
    let mut rest = command;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(tail) = rest.strip_prefix("$$") {
            out.push_str("$$");
            rest = tail;
            continue;
        }
        let spliced = rest.strip_prefix("${").and_then(|inner| {
            let end = braces_end(inner)?;
            let reference = defaulted(&inner[..end])?;
            (reference.name == name).then(|| {
                let used = if reference.empty_is_unset && value.is_empty() {
                    reference.default
                } else {
                    value
                };
                (used, &inner[end + 1..])
            })
        });
        if let Some((used, tail)) = spliced {
            out.push_str(used);
            rest = tail;
            continue;
        }
        let matched = rest.strip_prefix(&braced).or_else(|| {
            // `$NAME_2` names something else.
            rest.strip_prefix(&bare)
                .filter(|tail| !tail.starts_with(is_name_char))
        });
        match matched {
            Some(tail) => {
                out.push_str(value);
                rest = tail;
            }
            None => {
                out.push('$');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The first character in `value` that would end the word of a bash
/// assignment `NAME=<value>` — unquoted whitespace, `;`, `&`, `|`, `<`, `>`,
/// `(` or `)` — or `None` when the value is one word, or an array `(…)`.
///
/// Past such a character bash does not keep reading the value: `NAME=foo
/// bar` runs `bar` with `NAME` set for it, and `NAME=a;b` runs `b`. A value
/// is bash source on purpose, but it is a value, so what would make it a
/// command is refused before bash sees it rather than run. Quotes, escapes,
/// `${…}` and `$(…)` are skipped over as bash reads them.
pub fn assignment_break(value: &str) -> Option<char> {
    // An array: `(` … `)` and nothing after it. Its elements are
    // separated by whitespace, which is what the parentheses are for.
    if let Some(inner) = value.strip_prefix('(') {
        let mut depth = 0usize;
        for (at, c) in inner.char_indices() {
            match c {
                '(' => depth += 1,
                ')' if depth == 0 => {
                    return inner[at + 1..].chars().next();
                }
                ')' => depth -= 1,
                _ => {}
            }
        }
        return None;
    }
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        let skipped = match c {
            '\\' => rest
                .chars()
                .nth(1)
                .map_or(rest.len(), |next| 1 + next.len_utf8()),
            '\'' => rest[1..].find('\'').map_or(rest.len(), |end| end + 2),
            '`' => rest[1..].find('`').map_or(rest.len(), |end| end + 2),
            '"' => double_quoted_len(rest),
            '$' if rest.starts_with("$(") => {
                substitution_end(&rest[2..]).map_or(rest.len(), |end| end + 3)
            }
            '$' if rest.starts_with("${") => {
                braces_end(&rest[2..]).map_or(rest.len(), |end| end + 3)
            }
            c if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')') => {
                return Some(c);
            }
            c => c.len_utf8(),
        };
        rest = &rest[skipped.min(rest.len())..];
    }
    None
}

/// How long the double-quoted string `text` starts with is, its quotes
/// included — all of `text` when it is never closed.
fn double_quoted_len(text: &str) -> usize {
    let mut at = 1;
    while at < text.len() {
        let rest = &text[at..];
        let c = rest.chars().next().unwrap_or_default();
        at += match c {
            '"' => return at + 1,
            '\\' => rest.chars().nth(1).map_or(1, |next| 1 + next.len_utf8()),
            '$' if rest.starts_with("$(") => {
                substitution_end(&rest[2..]).map_or(rest.len(), |end| end + 3)
            }
            '`' => rest[1..].find('`').map_or(rest.len(), |end| end + 2),
            c => c.len_utf8(),
        };
    }
    text.len()
}

/// A value saved while values were read as the inside of a double-quoted
/// string, rewritten as the right-hand side of a bash assignment that means
/// the same.
///
/// Then, `"`, `\` and `` ` `` outside a `$(…)` were escaped before the
/// value went between the quotes, so they were text; everything else —
/// `$NAME`, `$(…)`, whitespace, `;`, `&` — was read as double quotes read
/// it. The faithful rewrite is exactly that: the same escaping, and the
/// quotes around it. A value made only of characters an unquoted assignment
/// reads the same way is left as it was, so a plain `1` or `$HOME/x` does
/// not come back wrapped.
pub fn legacy_value_as_assignment(value: &str) -> String {
    let plain = value.chars().all(|c| {
        is_name_char(c) || matches!(c, '-' | '.' | '/' | ':' | '=' | ',' | '+' | '@' | '%' | '$')
    }) && !value.starts_with('~');
    if plain {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        if let Some(inner) = rest.strip_prefix("$(") {
            // A substitution's text is the inner command's own source,
            // where quotes are syntax: copied as it is, up to its `)`.
            let end = substitution_end(inner).map_or(inner.len(), |end| end + 1);
            out.push_str("$(");
            out.push_str(&inner[..end]);
            rest = &inner[end..];
            continue;
        }
        if matches!(c, '"' | '\\' | '`') {
            out.push('\\');
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_substitution_ends_where_a_shell_would_end_it() {
        // `rest` is what follows the opening `$(`; the offset is the `)`.
        fn end(rest: &str) -> Option<&str> {
            substitution_end(rest).map(|at| &rest[..at])
        }

        assert_eq!(end("echo hi)"), Some("echo hi"));
        assert_eq!(end("echo hi) trailing"), Some("echo hi"));
        // Nested substitutions and bare subshells are counted, not ended at.
        assert_eq!(end("echo $(echo in))"), Some("echo $(echo in)"));
        assert_eq!(end("(cd /tmp && pwd))"), Some("(cd /tmp && pwd)"));
        // A paren inside quotes is text.
        assert_eq!(end("echo 'a)b')"), Some("echo 'a)b'"));
        assert_eq!(end("echo \"a)b\")"), Some("echo \"a)b\""));
        // A quote inside the other kind of quote does not open a run.
        assert_eq!(end("echo \"it's )\")"), Some("echo \"it's )\""));
        // Backslash escapes the next character outside quotes and inside
        // double quotes...
        assert_eq!(end("echo \\))"), Some("echo \\)"));
        assert_eq!(end("echo \"\\\"\" )"), Some("echo \"\\\"\" "));
        // ...but not inside single quotes, where a backslash is a backslash.
        assert_eq!(end("echo '\\')"), Some("echo '\\'"));
        // Never closed.
        assert_eq!(end("echo unterminated"), None);
        assert_eq!(end("echo 'unclosed quote)"), None);
        assert_eq!(end("echo $(nested unclosed)"), None);
        // Empty is closed immediately.
        assert_eq!(end(")"), Some(""));
    }

    #[test]
    fn a_default_is_read_as_bash_reads_it() {
        assert_eq!(
            defaulted("A:-x y"),
            Some(Defaulted {
                name: "A",
                empty_is_unset: true,
                default: "x y"
            })
        );
        assert_eq!(
            defaulted("A-x"),
            Some(Defaulted {
                name: "A",
                empty_is_unset: false,
                default: "x"
            })
        );
        assert_eq!(defaulted("A"), None);
        assert_eq!(defaulted("1A:-x"), None);
        assert_eq!(braces_end("A:-${B:-c}} tail"), Some(10));
    }

    /// Run through bash as an assignment, the rewrite has to give what the
    /// old reading gave: the value between double quotes with `"`, `\` and
    /// `` ` `` escaped outside a substitution.
    #[test]
    fn a_legacy_value_keeps_its_meaning_as_an_assignment() {
        let run = |value: &str| {
            let script = format!("V={}\nprintf %s \"$V\"", legacy_value_as_assignment(value));
            let out = std::process::Command::new("bash")
                .args(["-euf", "-c", &script])
                .env("R", "/r")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{value}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        assert_eq!(run("1"), "1");
        assert_eq!(run("-v $R:$R"), "-v /r:/r");
        // Without whitespace, still not live bash: these used to run `b`,
        // background the assignment, or fail to parse.
        assert_eq!(run("a;b"), "a;b");
        assert_eq!(run("https://h?a=1&b=2"), "https://h?a=1&b=2");
        assert_eq!(run("it's"), "it's");
        assert_eq!(run("a|b>c"), "a|b>c");
        // The three characters the old escaping made text.
        assert_eq!(run("say \"hi\""), "say \"hi\"");
        assert_eq!(run("a\\b"), "a\\b");
        // A substitution's own quotes are its syntax.
        assert_eq!(run("$(echo \"x y\")"), "x y");
        assert_eq!(run("[$(echo 'a)b')]"), "[a)b]");
        // Plain values are left alone.
        assert_eq!(legacy_value_as_assignment("$HOME/x"), "$HOME/x");
        assert_eq!(legacy_value_as_assignment("a b"), "\"a b\"");
    }

    #[test]
    fn a_value_that_would_run_something_is_found() {
        for one_word in [
            "plain",
            "\"a b\"",
            "'a b'",
            "a\\ b",
            "$(echo a b)",
            "\"$(echo \"a b\")\"",
            "${X:-a b}",
            "pre\"a b\"post",
            "(a \"b c\" $(d e))",
            "()",
            "`echo a b`",
            "",
        ] {
            assert_eq!(assignment_break(one_word), None, "{one_word}");
        }
        assert_eq!(assignment_break("foo bar"), Some(' '));
        assert_eq!(assignment_break("a;b"), Some(';'));
        assert_eq!(assignment_break("x?a=1&b=2"), Some('&'));
        assert_eq!(assignment_break("\"a\" b"), Some(' '));
        assert_eq!(assignment_break("a\nb"), Some('\n'));
        assert_eq!(assignment_break("(a b) c"), Some(' '));
        assert_eq!(assignment_break("a>b"), Some('>'));
    }

    #[test]
    fn a_rename_touches_only_the_name() {
        let rename = |text: &str| rename_var_refs(text, "OLD", "NEW");
        assert_eq!(rename("claude $OLD --x"), "claude $NEW --x");
        assert_eq!(rename("a ${OLD} b ${OLD:-d}"), "a ${NEW} b ${NEW:-d}");
        assert_eq!(rename("$OLD_MORE $OLDER $$OLD"), "$OLD_MORE $OLDER $$OLD");
        assert_eq!(rename("x$OLD"), "x$NEW");
        assert_eq!(rename("tail $"), "tail $");
    }
}
