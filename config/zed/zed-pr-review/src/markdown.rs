//! Markdown-to-`ratatui` renderer built on `pulldown-cmark`.
//!
//! Used by the `ctrl-shift-f` feedback viewer to render GitHub review comments,
//! staged replies, and staged review comments as styled terminal preview lines.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::feedback_view::highlight_code_line;

#[derive(Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(u64),
}

struct CodeBlockState {
    lang: String,
    is_suggestion: bool,
    buf: String,
}

struct LinkState {
    url: String,
    label: String,
    is_image: bool,
}

/// Render Markdown text into styled `ratatui` lines with a fixed leading indent.
///
/// `base_style` is applied to normal prose (e.g. `Color::Green` for local staged replies).
/// `default_code_ext` is used to syntax-highlight GitHub ```` ```suggestion ```` blocks.
pub(crate) fn render_markdown(
    input: &str,
    indent: &str,
    base_style: Style,
    default_code_ext: Option<&str>,
) -> Vec<Line<'static>> {
    let cleaned = sanitize_input(input);
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(&cleaned, options);

    let mut renderer = Renderer {
        indent: indent.to_owned(),
        base_style,
        default_code_ext: default_code_ext.map(str::to_owned),
        lines: Vec::new(),
        current_spans: Vec::new(),
        style_stack: vec![base_style],
        quote_depth: 0,
        list_stack: Vec::new(),
        pending_list_indent: 0,
        pending_list_marker: None,
        code_block: None,
        link_stack: Vec::new(),
        in_table_head: false,
        table_cell_index: 0,
        table_col_count: 0,
        needs_blank_line: false,
    };

    for event in parser {
        renderer.handle_event(event);
    }
    renderer.finish()
}

struct Renderer {
    indent: String,
    base_style: Style,
    default_code_ext: Option<String>,
    lines: Vec<Line<'static>>,
    current_spans: Vec<Span<'static>>,
    style_stack: Vec<Style>,
    quote_depth: usize,
    list_stack: Vec<ListKind>,
    pending_list_indent: usize,
    pending_list_marker: Option<Span<'static>>,
    code_block: Option<CodeBlockState>,
    link_stack: Vec<LinkState>,
    in_table_head: bool,
    table_cell_index: usize,
    table_col_count: usize,
    needs_blank_line: bool,
}

impl Renderer {
    fn current_style(&self) -> Style {
        *self.style_stack.last().unwrap_or(&self.base_style)
    }

    fn make_prefix(&self) -> Vec<Span<'static>> {
        let mut spans = Vec::with_capacity(self.quote_depth + 1);
        if !self.indent.is_empty() {
            spans.push(Span::raw(self.indent.clone()));
        }
        for _ in 0..self.quote_depth {
            spans.push(Span::styled("│ ", Style::default().fg(Color::DarkGray)));
        }
        spans
    }

    fn emit_blank_separator_if_needed(&mut self) {
        if self.needs_blank_line && !self.lines.is_empty() {
            if self.quote_depth > 0 {
                self.lines.push(Line::from(self.make_prefix()));
            } else {
                self.lines.push(Line::from(""));
            }
        }
        self.needs_blank_line = false;
    }

    fn ensure_line_started(&mut self) {
        if !self.current_spans.is_empty() {
            return;
        }
        self.emit_blank_separator_if_needed();
        self.current_spans = self.make_prefix();
        if let Some(marker) = self.pending_list_marker.take() {
            if self.pending_list_indent > 0 {
                self.current_spans
                    .push(Span::raw(" ".repeat(self.pending_list_indent)));
            }
            self.current_spans.push(marker);
            self.pending_list_indent = 0;
        }
    }

    fn flush_line(&mut self) {
        if !self.current_spans.is_empty() {
            let spans = std::mem::take(&mut self.current_spans);
            self.lines.push(Line::from(spans));
        }
    }

    fn push_text(&mut self, text: &str, style: Style) {
        let clean = sanitize_inline(text);
        if let Some(link) = self.link_stack.last_mut() {
            link.label.push_str(&clean);
            if link.is_image {
                // Image alt text is rendered on End(Image).
                return;
            }
        }
        if clean.is_empty() {
            return;
        }
        self.ensure_line_started();
        self.current_spans.push(Span::styled(clean, style));
    }

    fn handle_event(&mut self, event: Event<'_>) {
        if let Some(ref mut cb) = self.code_block {
            match event {
                Event::Text(text) => {
                    cb.buf.push_str(&text);
                    return;
                }
                Event::End(TagEnd::CodeBlock) => {
                    let cb = self.code_block.take().expect("code block active");
                    self.emit_code_block(cb);
                    self.needs_blank_line = self.list_stack.is_empty();
                    return;
                }
                _ => return,
            }
        }

        match event {
            Event::Start(tag) => self.start_tag(tag),
            Event::End(tag) => self.end_tag(tag),
            Event::Text(text) => {
                let style = self.current_style();
                self.push_text(&text, style);
            }
            Event::Code(code) => {
                let style = Style::default().fg(Color::Yellow);
                self.push_text(&code, style);
            }
            Event::SoftBreak | Event::HardBreak => {
                self.flush_line();
            }
            Event::Rule => {
                self.flush_line();
                self.emit_blank_separator_if_needed();
                let mut spans = self.make_prefix();
                spans.push(Span::styled(
                    "────────────────────────",
                    Style::default().fg(Color::DarkGray),
                ));
                self.lines.push(Line::from(spans));
                self.needs_blank_line = true;
            }
            Event::TaskListMarker(checked) => {
                self.pending_list_marker = Some(if checked {
                    Span::styled(
                        "☑ ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::styled("☐ ", Style::default().fg(Color::DarkGray))
                });
            }
            Event::InlineHtml(html) | Event::Html(html) => {
                let trimmed = html.trim();
                if trimmed.eq_ignore_ascii_case("<br>")
                    || trimmed.eq_ignore_ascii_case("<br/>")
                    || trimmed.eq_ignore_ascii_case("<br />")
                {
                    self.flush_line();
                } else {
                    let clean = sanitize_inline(trimmed);
                    if !clean.is_empty() {
                        self.ensure_line_started();
                        self.current_spans
                            .push(Span::styled(clean, Style::default().fg(Color::DarkGray)));
                    }
                }
            }
            Event::FootnoteReference(name) => {
                self.ensure_line_started();
                self.current_spans.push(Span::styled(
                    format!("[^{}]", sanitize_inline(&name)),
                    Style::default().fg(Color::Cyan),
                ));
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                let style = Style::default().fg(Color::Yellow);
                self.push_text(&math, style);
            }
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if !self.list_stack.is_empty() {
                    // Tight/loose list paragraph starts on the item's line.
                    self.needs_blank_line = false;
                }
            }
            Tag::Heading { level, .. } => {
                self.flush_line();
                let style = match level {
                    HeadingLevel::H1 => Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                    HeadingLevel::H2 => Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                    _ => Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD),
                };
                self.style_stack.push(style);
            }
            Tag::BlockQuote(_) => {
                self.flush_line();
                self.emit_blank_separator_if_needed();
                self.quote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush_line();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase(),
                    CodeBlockKind::Indented => String::new(),
                };
                let is_suggestion = lang == "suggestion";
                self.code_block = Some(CodeBlockState {
                    lang,
                    is_suggestion,
                    buf: String::new(),
                });
            }
            Tag::List(start_num) => {
                self.flush_line();
                if self.list_stack.is_empty() {
                    self.emit_blank_separator_if_needed();
                } else {
                    self.needs_blank_line = false;
                }
                let kind = match start_num {
                    Some(n) => ListKind::Ordered(n),
                    None => ListKind::Unordered,
                };
                self.list_stack.push(kind);
            }
            Tag::Item => {
                self.flush_line();
                let depth = self.list_stack.len().saturating_sub(1);
                let marker_style = if self.base_style.fg.is_some() {
                    self.base_style.add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Cyan)
                };
                let marker = match self.list_stack.last_mut() {
                    Some(ListKind::Ordered(n)) => {
                        let current = *n;
                        *n += 1;
                        Span::styled(format!("{current}. "), marker_style)
                    }
                    _ => {
                        let bullet = if depth > 0 { "◦ " } else { "• " };
                        Span::styled(bullet, marker_style)
                    }
                };
                self.pending_list_indent = depth * 2;
                self.pending_list_marker = Some(marker);
            }
            Tag::Emphasis => {
                let s = self.current_style().add_modifier(Modifier::ITALIC);
                self.style_stack.push(s);
            }
            Tag::Strong => {
                let s = self.current_style().add_modifier(Modifier::BOLD);
                self.style_stack.push(s);
            }
            Tag::Strikethrough => {
                let s = self
                    .current_style()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::CROSSED_OUT);
                self.style_stack.push(s);
            }
            Tag::Link { dest_url, .. } => {
                let s = self
                    .current_style()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::UNDERLINED);
                self.style_stack.push(s);
                self.link_stack.push(LinkState {
                    url: sanitize_inline(&dest_url),
                    label: String::new(),
                    is_image: false,
                });
            }
            Tag::Image { dest_url, .. } => {
                self.link_stack.push(LinkState {
                    url: sanitize_inline(&dest_url),
                    label: String::new(),
                    is_image: true,
                });
            }
            Tag::Table(_) => {
                self.flush_line();
                self.emit_blank_separator_if_needed();
                self.table_col_count = 0;
            }
            Tag::TableHead => {
                self.in_table_head = true;
                self.table_cell_index = 0;
                let s = self.current_style().add_modifier(Modifier::BOLD);
                self.style_stack.push(s);
            }
            Tag::TableRow => {
                self.table_cell_index = 0;
            }
            Tag::TableCell => {
                self.ensure_line_started();
                if self.table_cell_index > 0 {
                    self.current_spans
                        .push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
                }
                self.table_cell_index += 1;
                if self.in_table_head {
                    self.table_col_count += 1;
                }
            }
            _ => {}
        }
    }

    fn end_tag(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush_line();
                self.needs_blank_line = self.list_stack.is_empty();
            }
            TagEnd::Heading(_) => {
                self.style_stack.pop();
                self.flush_line();
                self.needs_blank_line = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush_line();
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.needs_blank_line = true;
            }
            TagEnd::List(_) => {
                self.flush_line();
                self.list_stack.pop();
                self.needs_blank_line = self.list_stack.is_empty();
            }
            TagEnd::Item => {
                self.flush_line();
                self.pending_list_marker = None;
                self.pending_list_indent = 0;
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.style_stack.pop();
            }
            TagEnd::Link => {
                self.style_stack.pop();
                if let Some(link) = self.link_stack.pop()
                    && !link.url.is_empty()
                    && link.url != link.label
                {
                    self.ensure_line_started();
                    self.current_spans.push(Span::styled(
                        format!(" ({})", link.url),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
            }
            TagEnd::Image => {
                if let Some(img) = self.link_stack.pop() {
                    self.ensure_line_started();
                    let label = if img.label.is_empty() {
                        "[image]".to_owned()
                    } else {
                        format!("[image: {}]", img.label)
                    };
                    self.current_spans
                        .push(Span::styled(label, Style::default().fg(Color::Magenta)));
                    if !img.url.is_empty() {
                        self.current_spans.push(Span::styled(
                            format!(" ({})", img.url),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                }
            }
            TagEnd::TableHead => {
                self.style_stack.pop();
                self.flush_line();
                self.in_table_head = false;
                if self.table_col_count > 0 {
                    let sep = vec!["───"; self.table_col_count].join("─┼─");
                    let mut spans = self.make_prefix();
                    spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
                    self.lines.push(Line::from(spans));
                }
            }
            TagEnd::TableRow => {
                self.flush_line();
            }
            TagEnd::Table => {
                self.flush_line();
                self.needs_blank_line = true;
            }
            _ => {}
        }
    }

    fn emit_code_block(&mut self, cb: CodeBlockState) {
        self.emit_blank_separator_if_needed();
        let (header_label, border_color, header_style) = if cb.is_suggestion {
            (
                "╭─ suggestion".to_owned(),
                Color::Green,
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )
        } else if cb.lang.is_empty() {
            (
                "╭─".to_owned(),
                Color::DarkGray,
                Style::default().fg(Color::DarkGray),
            )
        } else {
            (
                format!("╭─ {}", sanitize_inline(&cb.lang)),
                Color::DarkGray,
                Style::default().fg(Color::DarkGray),
            )
        };

        let mut header = self.make_prefix();
        header.push(Span::styled(header_label, header_style));
        self.lines.push(Line::from(header));

        let ext = lang_to_ext(&cb.lang, self.default_code_ext.as_deref());
        let trimmed = cb.buf.strip_suffix('\n').unwrap_or(&cb.buf);
        for raw_line in trimmed.split('\n') {
            let clean = sanitize_inline(raw_line.strip_suffix('\r').unwrap_or(raw_line));
            let mut spans = self.make_prefix();
            spans.push(Span::styled("│ ", Style::default().fg(border_color)));
            spans.extend(highlight_code_line(&clean, ext));
            self.lines.push(Line::from(spans));
        }

        let mut footer = self.make_prefix();
        footer.push(Span::styled("╰─", Style::default().fg(border_color)));
        self.lines.push(Line::from(footer));
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush_line();
        self.lines
    }
}

/// Strip terminal escape sequences and control characters from the full Markdown input
/// before parsing (preserving newlines and tabs for Markdown structure).
fn sanitize_input(text: &str) -> String {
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

/// Normalize inline text for terminal display without truncating long paragraphs.
fn sanitize_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\t' {
            out.push_str("    ");
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn lang_to_ext<'a>(lang: &'a str, default_ext: Option<&'a str>) -> &'a str {
    match lang {
        "rust" | "rs" => "rs",
        "typescript" | "ts" => "ts",
        "tsx" => "tsx",
        "javascript" | "js" | "mjs" | "cjs" => "js",
        "jsx" => "jsx",
        "python" | "py" => "py",
        "go" | "golang" => "go",
        "bash" | "sh" | "zsh" | "shell" => "sh",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "sql" => "sql",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "c++" => "cpp",
        "java" => "java",
        "swift" => "swift",
        "suggestion" => default_ext.unwrap_or(""),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn renders_headings_lists_and_horizontal_rules() {
        let md = "# Title\n\n## Subtitle\n\n- first\n  - nested\n\n1. ordered\n\n- [x] done\n- [ ] todo\n\n---";
        let lines = render_markdown(md, "  ", Style::default(), None);
        let texts: Vec<String> = lines.iter().map(line_text).collect();

        assert_eq!(texts[0], "  Title");
        assert!(
            lines[0].spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            lines[0].spans[1]
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert!(texts.contains(&"  Subtitle".to_owned()));
        assert!(texts.contains(&"  • first".to_owned()));
        assert!(texts.contains(&"    ◦ nested".to_owned()));
        assert!(texts.contains(&"  1. ordered".to_owned()));
        assert!(texts.contains(&"  ☑ done".to_owned()));
        assert!(texts.contains(&"  ☐ todo".to_owned()));
        assert!(texts.iter().any(|t| t.contains("────")));
    }

    #[test]
    fn renders_inline_formatting_entities_and_snake_case() {
        let md = "Use `foo_bar` with **bold**, *italic*, ~~old~~, a &amp; b, and snake_case_name.";
        let lines = render_markdown(md, "", Style::default(), None);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            line_text(&lines[0]),
            "Use foo_bar with bold, italic, old, a & b, and snake_case_name."
        );
        let spans = &lines[0].spans;
        assert!(
            spans
                .iter()
                .any(|s| s.content == "foo_bar" && s.style.fg == Some(Color::Yellow))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "bold" && s.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "italic" && s.style.add_modifier.contains(Modifier::ITALIC))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "old" && s.style.add_modifier.contains(Modifier::CROSSED_OUT))
        );
        assert!(spans.iter().any(|s| s.content.contains("snake_case_name")
            && !s.style.add_modifier.contains(Modifier::ITALIC)));
    }

    #[test]
    fn renders_inline_and_reference_links_and_backslash_escapes() {
        let md = "See [the docs][1] and \\- an agent\n\n[1]: https://example.com";
        let lines = render_markdown(md, "", Style::default(), None);
        assert_eq!(
            line_text(&lines[0]),
            "See the docs (https://example.com) and - an agent"
        );
        assert!(lines[0].spans.iter().any(|s| {
            s.content == "the docs"
                && s.style.fg == Some(Color::Cyan)
                && s.style.add_modifier.contains(Modifier::UNDERLINED)
        }));
    }

    #[test]
    fn renders_fenced_code_and_suggestion_blocks_with_highlighting() {
        let md = "```rust\npub fn hi() {}\n```\n\n```suggestion\nlet x = 42;\n```";
        let lines = render_markdown(md, "  ", Style::default(), Some("rs"));
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(texts[0], "  ╭─ rust");
        assert_eq!(texts[1], "  │ pub fn hi() {}");
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|s| s.content == "pub" && s.style.fg == Some(Color::Magenta))
        );
        assert_eq!(texts[2], "  ╰─");
        assert_eq!(texts[3], "");
        assert_eq!(texts[4], "  ╭─ suggestion");
        assert_eq!(texts[5], "  │ let x = 42;");
        assert!(
            lines[5]
                .spans
                .iter()
                .any(|s| s.content == "let" && s.style.fg == Some(Color::Magenta))
        );
        assert_eq!(texts[6], "  ╰─");
    }

    #[test]
    fn renders_blockquotes_and_nested_code_fences() {
        let md = "> **Agent note**\n>\n> ```rs\n> let a = 1;\n> ```\n>\n> \\- an agent";
        let lines = render_markdown(md, "  ", Style::default(), None);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(texts[0], "  │ Agent note");
        assert_eq!(texts[1], "  │ ");
        assert_eq!(texts[2], "  │ ╭─ rs");
        assert_eq!(texts[3], "  │ │ let a = 1;");
        assert_eq!(texts[4], "  │ ╰─");
        assert_eq!(texts[5], "  │ ");
        assert_eq!(texts[6], "  │ - an agent");
    }

    #[test]
    fn renders_pipe_tables() {
        let md = "| Key | Value |\n| --- | --- |\n| `a` | **1** |";
        let lines = render_markdown(md, "", Style::default(), None);
        assert_eq!(lines.len(), 3);
        assert_eq!(line_text(&lines[0]), "Key │ Value");
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(line_text(&lines[1]).contains("─┼─"));
        assert_eq!(line_text(&lines[2]), "a │ 1");
    }

    #[test]
    fn strips_ansi_escape_sequences_without_truncating_long_lines() {
        let long = "a".repeat(700);
        let md = format!("\x1b[31m{long}\x1b[0m");
        let lines = render_markdown(&md, "", Style::default(), None);
        assert_eq!(line_text(&lines[0]), long);
    }
}
