//! Shared ANSI sanitization and lightweight syntax highlighting for terminal previews.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

/// Strip terminal escape sequences and control characters from text while
/// preserving newlines and tabs (suitable for Markdown input before parsing).
pub(crate) fn sanitize_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\n' || c == '\r' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Normalize a single line of text for terminal display without truncating long lines:
/// strips ANSI escape sequences, expands tabs to 4 spaces, and removes control chars.
pub(crate) fn sanitize_inline(text: &str) -> String {
    let stripped = if text.contains('\x1b') {
        std::borrow::Cow::Owned(sanitize_ansi(text))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let mut out = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        if c == '\t' {
            out.push_str("    ");
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Lightweight, dependency-free syntax highlighting for common languages.
/// Uses UTF-8 byte slicing (`char_indices`) and preserves full line length.
pub(crate) fn highlight_code_line(line: &str, ext: &str) -> Vec<Span<'static>> {
    let clean = sanitize_inline(line);
    let trimmed = clean.trim_start();
    let hash_comments = matches!(ext, "py" | "sh" | "zsh" | "bash" | "toml" | "yaml" | "yml");
    let slash_comments = matches!(
        ext,
        "rs" | "ts" | "tsx" | "js" | "jsx" | "go" | "c" | "h" | "cpp" | "cc" | "java" | "swift"
    );

    if (slash_comments
        && (trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*')))
        || (hash_comments && trimmed.starts_with('#'))
        || (ext == "sql" && trimmed.starts_with("--"))
    {
        return vec![Span::styled(clean, Style::default().fg(Color::DarkGray))];
    }

    let keywords: &[&str] = match ext {
        "rs" => &[
            "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait", "for", "in", "if",
            "else", "match", "return", "use", "mod", "const", "static", "async", "await", "where",
            "type", "Self", "self", "true", "false", "while", "loop", "break", "continue",
        ],
        "ts" | "tsx" | "js" | "jsx" => &[
            "function",
            "const",
            "let",
            "var",
            "return",
            "if",
            "else",
            "for",
            "while",
            "import",
            "export",
            "from",
            "type",
            "interface",
            "class",
            "async",
            "await",
            "new",
            "true",
            "false",
            "null",
            "undefined",
            "switch",
            "case",
            "try",
            "catch",
            "throw",
        ],
        "py" => &[
            "def", "class", "return", "if", "elif", "else", "for", "in", "while", "import", "from",
            "as", "with", "try", "except", "raise", "pass", "None", "True", "False", "async",
            "await", "and", "or", "not",
        ],
        "go" => &[
            "func",
            "var",
            "const",
            "type",
            "struct",
            "interface",
            "if",
            "else",
            "for",
            "range",
            "return",
            "package",
            "import",
            "defer",
            "go",
            "select",
            "case",
            "switch",
            "true",
            "false",
            "nil",
        ],
        "sh" | "zsh" | "bash" => &[
            "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "case", "esac", "local",
            "export", "return", "function",
        ],
        _ => &[],
    };

    let mut spans = Vec::new();
    let bytes = clean.as_bytes();
    let len = clean.len();
    let mut i = 0;

    while i < len {
        let ch = clean[i..].chars().next().unwrap();

        // Inline comment
        if slash_comments && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            spans.push(Span::styled(
                clean[i..].to_owned(),
                Style::default().fg(Color::DarkGray),
            ));
            break;
        }
        if hash_comments && ch == '#' {
            spans.push(Span::styled(
                clean[i..].to_owned(),
                Style::default().fg(Color::DarkGray),
            ));
            break;
        }

        // String literal
        if ch == '"' || ch == '\'' || ch == '`' {
            let quote = ch;
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let c = clean[i..].chars().next().unwrap();
                if c == '\\' {
                    i += 1;
                    if i < len {
                        let next = clean[i..].chars().next().unwrap();
                        i += next.len_utf8();
                    }
                    continue;
                }
                i += c.len_utf8();
                if c == quote {
                    break;
                }
            }
            spans.push(Span::styled(
                clean[start..i].to_owned(),
                Style::default().fg(Color::Green),
            ));
            continue;
        }

        // Number literal
        if ch.is_ascii_digit() {
            let start = i;
            while i < len {
                let b = bytes[i];
                if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' {
                    i += 1;
                } else {
                    break;
                }
            }
            spans.push(Span::styled(
                clean[start..i].to_owned(),
                Style::default().fg(Color::Yellow),
            ));
            continue;
        }

        // Identifier or keyword
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < len {
                let b = bytes[i];
                if b.is_ascii_alphanumeric() || b == b'_' {
                    i += 1;
                } else {
                    break;
                }
            }
            let word = &clean[start..i];
            let style = if keywords.contains(&word) {
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD)
            } else if bytes[start].is_ascii_uppercase() {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            spans.push(Span::styled(word.to_owned(), style));
            continue;
        }

        // Other punctuation/whitespace/non-ASCII
        let start = i;
        i += ch.len_utf8();
        while i < len {
            let c = clean[i..].chars().next().unwrap();
            if c.is_ascii_alphanumeric()
                || c == '_'
                || c == '"'
                || c == '\''
                || c == '`'
                || (slash_comments && c == '/')
                || (hash_comments && c == '#')
            {
                break;
            }
            i += c.len_utf8();
        }
        spans.push(Span::raw(clean[start..i].to_owned()));
    }

    spans
}
