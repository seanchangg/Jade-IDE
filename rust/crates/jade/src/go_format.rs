//! gofmt on save for Go files (docs/go-mode.md).
//!
//! ⌘S runs the buffer of a `.go` file through `gofmt` before the write. Go has
//! one format, so there is no style choice and no configuration file.
//! [`jade_build::go::formatter`] has the search order for the binary.
//!
//! `gofmt` has no caret option. It changes almost nothing but white space, so
//! the caret keeps its position in the sequence of the other characters
//! ([`caret_after`]).

/// What one format pass did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// `gofmt` changed the text. `cursor` is the new byte offset of the caret.
    Formatted { text: String, cursor: usize },
    /// The text already has the `gofmt` format.
    Unchanged,
    /// The machine has no `gofmt`.
    NoBinary,
    /// `gofmt` did not accept the text (a syntax error). The message has the
    /// line and the column.
    Failed(String),
}

/// Format `text` with `gofmt`. `caret` is a byte offset into `text`.
pub fn format_text(text: &str, caret: usize) -> Outcome {
    let Some(gofmt) = jade_build::go::formatter() else {
        return Outcome::NoBinary;
    };
    match jade_build::go::format(&gofmt, text) {
        Ok(formatted) if formatted == text => Outcome::Unchanged,
        Ok(formatted) => {
            let cursor = caret_after(text, &formatted, caret);
            Outcome::Formatted {
                text: formatted,
                cursor,
            }
        }
        Err(message) => Outcome::Failed(message),
    }
}

/// The byte offset in `new` that is after the same number of characters that
/// are not white space as `caret` is in `old`. The caret thus stays after the
/// same token when only the white space changes.
///
/// A caret with only white space before it on its line also keeps its line.
/// `gofmt` removes the tab of an indent-only line, so the offset after the
/// token is on the line above. The caret thus moves past the same number of
/// newlines that it had after the token in `old`. It does not move past a
/// token, and it does not move onto the line of the next token when it was on
/// an earlier line. A caret directly before a token on its line goes directly
/// before that token.
fn caret_after(old: &str, new: &str, caret: usize) -> usize {
    let caret = caret.min(old.len());
    // `solid` counts the tokens before the caret, and `lines` counts the
    // newlines between the last of them and the caret. `gap` counts the
    // newlines between the caret and the next token, and `above` is true if
    // the caret is on a line above the next token.
    let (mut solid, mut lines, mut gap, mut above) = (0, 0, 0, false);
    for (i, c) in old.char_indices() {
        if i < caret {
            if !c.is_whitespace() {
                solid += 1;
                lines = 0;
            } else if c == '\n' {
                lines += 1;
            }
        } else if c == '\n' {
            gap += 1;
        } else if !c.is_whitespace() {
            above = gap > 0;
            break;
        }
    }
    let start = if solid == 0 {
        0
    } else {
        match new
            .char_indices()
            .filter(|(_, c)| !c.is_whitespace())
            .nth(solid - 1)
        {
            Some((i, c)) => i + c.len_utf8(),
            None => return new.len(),
        }
    };
    if lines == 0 {
        return start;
    }
    // The offset after each newline in the white space that follows `start`,
    // and the offset of the next token.
    let mut ends = Vec::new();
    let mut next = None;
    for (i, c) in new[start..].char_indices() {
        if c == '\n' {
            ends.push(start + i + 1);
        } else if !c.is_whitespace() {
            next = Some(start + i);
            break;
        }
    }
    if let Some(next) = next {
        if gap == 0 {
            return next;
        }
        if above {
            ends.pop();
        }
    }
    match lines.min(ends.len()) {
        0 => start,
        moves => ends[moves - 1],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_caret_stays_after_the_same_token() {
        let old = "package main\nfunc main(){\nx:=1\n}\n";
        let new = "package main\n\nfunc main() {\n\tx := 1\n}\n";
        // After `x` in the old text → after `x` in the new text.
        let caret = old.find("x:=").unwrap() + 1;
        assert_eq!(caret_after(old, new, caret), new.find("x :=").unwrap() + 1);
        // The start stays the start, and the end of the code stays the end of
        // the code.
        assert_eq!(caret_after(old, new, 0), 0);
        assert_eq!(caret_after(old, new, old.len() - 1), new.rfind('}').unwrap() + 1);
        // The caret on the empty last line stays on that line.
        assert_eq!(caret_after(old, new, old.len()), new.len());
    }

    // The `new` text of each test below is the real `gofmt` output for `old`.

    #[test]
    fn the_caret_stays_on_an_indent_only_line() {
        // The Return key in a function body gives a line with only a tab.
        // `gofmt` removes the tab, and the caret stays on the empty line.
        let old = "package main\n\nfunc main() {\n\t\n}\n";
        let new = "package main\n\nfunc main() {\n\n}\n";
        let caret = old.find("{\n\t").unwrap() + 3;
        assert_eq!(caret_after(old, new, caret), new.find("{\n\n").unwrap() + 2);

        // Two indent-only lines become one empty line. The caret stays on
        // it, and does not go onto the line of `}`.
        let old = "package main\n\nfunc main() {\n\tx := 1\n\t\n\t\n}\n";
        let new = "package main\n\nfunc main() {\n\tx := 1\n\n}\n";
        let caret = old.rfind("\t\n}").unwrap() + 1;
        assert_eq!(caret_after(old, new, caret), new.find("1\n\n").unwrap() + 2);

        // A caret in the indent of a statement goes directly before it.
        let old = "package main\nfunc main(){\n  x:=1\n}\n";
        let new = "package main\n\nfunc main() {\n\tx := 1\n}\n";
        let x = new.find("x :=").unwrap();
        assert_eq!(caret_after(old, new, old.find("x:=").unwrap()), x);
        assert_eq!(caret_after(old, new, old.find("  x:=").unwrap()), x);
    }

    #[test]
    fn the_caret_at_the_start_stays_at_the_start() {
        let old = "\n\npackage main\nfunc main(){}\n";
        let new = "package main\n\nfunc main() {}\n";
        assert_eq!(caret_after(old, new, 0), 0);
        assert_eq!(caret_after(old, new, 1), 0);
    }

    #[test]
    fn the_caret_at_the_end_stays_in_the_text() {
        // `gofmt` removes the blank lines at the end of the text.
        let old = "package main\n\nfunc main() {\n}\n\n\n";
        let new = "package main\n\nfunc main() {\n}\n";
        assert_eq!(caret_after(old, new, old.len()), new.len());
        assert_eq!(caret_after(old, new, old.len() + 5), new.len());
    }

    #[test]
    fn format_text_reports_each_outcome() {
        if jade_build::go::formatter().is_none() {
            assert_eq!(format_text("package main\n", 0), Outcome::NoBinary);
            return;
        }
        assert_eq!(format_text("package main\n", 0), Outcome::Unchanged);
        match format_text("package main\nfunc main(){}\n", 0) {
            Outcome::Formatted { text, .. } => {
                assert_eq!(text, "package main\n\nfunc main() {}\n")
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(format_text("package main\nfunc {\n", 0), Outcome::Failed(_)));
    }
}
