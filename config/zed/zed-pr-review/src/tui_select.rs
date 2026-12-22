//! Pane-aware mouse drag selection and visual-to-logical line mapping for TUI views.
//!
//! Wrapped paragraphs are pre-wrapped into styled visual rows that remember the
//! source logical line and byte span they came from. Dragging across soft-wrapped
//! rows rejoins them using the original logical line text without inserting
//! spurious line breaks.

use std::io::{self, Write};
use std::ops::Range;

use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::{
    Attribute, Attributes, Color as CrosstermColor, Print, SetAttributes, SetBackgroundColor,
    SetForegroundColor,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::log_view::is_valid_web_url;
use crate::markdown::LinkRange;

#[derive(Clone, Debug, PartialEq, Eq)]
struct VisualRow {
    logical_idx: usize,
    byte_start: usize,
    byte_end: usize,
}

/// Styled lines pre-wrapped to a fixed viewport width, together with the
/// logical-line mapping needed to extract unwrapped text on drag selection.
#[derive(Clone, Debug, Default)]
pub(crate) struct WrappedLines {
    logical_lines: Vec<String>,
    visual_lines: Vec<Line<'static>>,
    rows: Vec<VisualRow>,
}

impl WrappedLines {
    pub(crate) fn wrap(lines: &[Line<'static>], width: u16) -> Self {
        let max_w = width.max(1) as usize;
        let mut logical_lines = Vec::with_capacity(lines.len());
        let mut visual_lines = Vec::with_capacity(lines.len());
        let mut rows = Vec::with_capacity(lines.len());

        for (logical_idx, line) in lines.iter().enumerate() {
            let mut logical_text = String::new();
            let mut span_ranges: Vec<(Range<usize>, Style)> = Vec::with_capacity(line.spans.len());
            for span in &line.spans {
                let start = logical_text.len();
                logical_text.push_str(span.content.as_ref());
                let end = logical_text.len();
                if start < end {
                    span_ranges.push((start..end, line.style.patch(span.style)));
                }
            }

            if logical_text.is_empty() {
                rows.push(VisualRow {
                    logical_idx,
                    byte_start: 0,
                    byte_end: 0,
                });
                visual_lines.push(Line::default());
                logical_lines.push(logical_text);
                continue;
            }

            let row_ranges = wrap_text_ranges(&logical_text, max_w);
            for range in row_ranges {
                visual_lines.push(slice_styled_line(
                    &logical_text,
                    &span_ranges,
                    range.start,
                    range.end,
                ));
                rows.push(VisualRow {
                    logical_idx,
                    byte_start: range.start,
                    byte_end: range.end,
                });
            }
            logical_lines.push(logical_text);
        }

        Self {
            logical_lines,
            visual_lines,
            rows,
        }
    }

    pub(crate) fn visual_lines(&self) -> &[Line<'static>] {
        &self.visual_lines
    }

    pub(crate) fn len(&self) -> usize {
        self.visual_lines.len()
    }

    /// Project logical `LinkRange`s onto visible screen rectangles for `rect` at `scroll_y`.
    /// Wrapped segments of the same logical link share the same `id` so OSC 8 terminals
    /// highlight the entire wrapped link together.
    pub(crate) fn visible_links(
        &self,
        rect: Rect,
        scroll_y: usize,
        links: &[LinkRange],
    ) -> Vec<VisualLink> {
        if links.is_empty() || rect.width == 0 || rect.height == 0 {
            return Vec::new();
        }
        let max_w = rect.width as usize;
        let mut out = Vec::new();
        for (offset, vrow) in self
            .rows
            .iter()
            .skip(scroll_y)
            .take(rect.height as usize)
            .enumerate()
        {
            let logical_text = &self.logical_lines[vrow.logical_idx];
            let screen_y = rect.y.saturating_add(offset as u16);
            for (link_id, link) in links.iter().enumerate() {
                if link.line != vrow.logical_idx {
                    continue;
                }
                let start = link.bytes.start.max(vrow.byte_start);
                let end = link.bytes.end.min(vrow.byte_end);
                if start >= end {
                    continue;
                }
                let col_start = display_width(&logical_text[vrow.byte_start..start]);
                let col_end = display_width(&logical_text[vrow.byte_start..end]).min(max_w);
                if col_start >= col_end {
                    continue;
                }
                out.push(VisualLink {
                    id: link_id,
                    rect: Rect::new(
                        rect.x.saturating_add(col_start as u16),
                        screen_y,
                        (col_end - col_start) as u16,
                        1,
                    ),
                    url: link.url.clone(),
                });
            }
        }
        out
    }
}

/// A visible on-screen hyperlink span (one row segment of a logical link).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VisualLink {
    pub(crate) id: usize,
    pub(crate) rect: Rect,
    pub(crate) url: String,
}

/// Re-emit visible link cells wrapped in OSC 8 hyperlinks so terminals like Zed
/// open them natively on Cmd-click (even across soft-wrapped lines and Markdown labels).
pub(crate) fn emit_osc8_hyperlinks(buf: &Buffer, links: &[VisualLink]) -> io::Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    let mut out = Vec::with_capacity(links.len() * 128);
    for link in links {
        if link.rect.width == 0 || link.rect.height == 0 || !is_valid_web_url(&link.url) {
            continue;
        }
        let y = link.rect.y;
        let x_end = link.rect.x.saturating_add(link.rect.width);
        queue!(out, MoveTo(link.rect.x, y))?;
        write!(out, "\x1b]8;id=zpr-{};{}\x1b\\", link.id, link.url)?;
        let mut x = link.rect.x;
        while x < x_end {
            let Some(cell) = buf.cell((x, y)) else {
                break;
            };
            let sym = cell.symbol();
            queue!(
                out,
                SetAttributes(Attributes::from(Attribute::Reset)),
                SetForegroundColor(to_crossterm_color(cell.fg)),
                SetBackgroundColor(to_crossterm_color(cell.bg)),
                SetAttributes(to_crossterm_attributes(cell.modifier)),
                Print(sym)
            )?;
            let step = UnicodeWidthStr::width(sym).max(1) as u16;
            x = x.saturating_add(step);
        }
        write!(out, "\x1b]8;;\x1b\\")?;
        queue!(out, SetAttributes(Attributes::from(Attribute::Reset)))?;
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(&out)?;
    stdout.flush()
}

fn to_crossterm_color(color: Color) -> CrosstermColor {
    match color {
        Color::Reset => CrosstermColor::Reset,
        Color::Black => CrosstermColor::Black,
        Color::Red => CrosstermColor::DarkRed,
        Color::Green => CrosstermColor::DarkGreen,
        Color::Yellow => CrosstermColor::DarkYellow,
        Color::Blue => CrosstermColor::DarkBlue,
        Color::Magenta => CrosstermColor::DarkMagenta,
        Color::Cyan => CrosstermColor::DarkCyan,
        Color::Gray => CrosstermColor::Grey,
        Color::DarkGray => CrosstermColor::DarkGrey,
        Color::LightRed => CrosstermColor::Red,
        Color::LightGreen => CrosstermColor::Green,
        Color::LightYellow => CrosstermColor::Yellow,
        Color::LightBlue => CrosstermColor::Blue,
        Color::LightMagenta => CrosstermColor::Magenta,
        Color::LightCyan => CrosstermColor::Cyan,
        Color::White => CrosstermColor::White,
        Color::Rgb(r, g, b) => CrosstermColor::Rgb { r, g, b },
        Color::Indexed(i) => CrosstermColor::AnsiValue(i),
    }
}

fn to_crossterm_attributes(modifier: Modifier) -> Attributes {
    let mut attrs = Attributes::default();
    if modifier.contains(Modifier::BOLD) {
        attrs.set(Attribute::Bold);
    }
    if modifier.contains(Modifier::DIM) {
        attrs.set(Attribute::Dim);
    }
    if modifier.contains(Modifier::ITALIC) {
        attrs.set(Attribute::Italic);
    }
    if modifier.contains(Modifier::UNDERLINED) {
        attrs.set(Attribute::Underlined);
    }
    if modifier.contains(Modifier::SLOW_BLINK) {
        attrs.set(Attribute::SlowBlink);
    }
    if modifier.contains(Modifier::RAPID_BLINK) {
        attrs.set(Attribute::RapidBlink);
    }
    if modifier.contains(Modifier::REVERSED) {
        attrs.set(Attribute::Reverse);
    }
    if modifier.contains(Modifier::HIDDEN) {
        attrs.set(Attribute::Hidden);
    }
    if modifier.contains(Modifier::CROSSED_OUT) {
        attrs.set(Attribute::CrossedOut);
    }
    attrs
}

/// A selectable rectangular pane on screen and the logical lines backing its visible rows.
#[derive(Clone, Debug)]
pub(crate) struct SelectablePane {
    pub(crate) rect: Rect,
    logical_lines: Vec<String>,
    rows: Vec<VisualRow>,
    scroll_x: usize,
}

impl SelectablePane {
    pub(crate) fn from_wrapped(rect: Rect, wrapped: &WrappedLines, scroll_y: usize) -> Self {
        let visible_rows = wrapped
            .rows
            .iter()
            .skip(scroll_y)
            .take(rect.height as usize)
            .cloned()
            .collect();
        Self {
            rect,
            logical_lines: wrapped.logical_lines.clone(),
            rows: visible_rows,
            scroll_x: 0,
        }
    }

    pub(crate) fn from_lines(rect: Rect, lines: &[Line<'_>], scroll_x: usize) -> Self {
        let mut logical_lines = Vec::with_capacity(lines.len());
        let mut rows = Vec::with_capacity(lines.len());
        for (idx, line) in lines.iter().take(rect.height as usize).enumerate() {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            let byte_end = text.len();
            logical_lines.push(text);
            rows.push(VisualRow {
                logical_idx: idx,
                byte_start: 0,
                byte_end,
            });
        }
        Self {
            rect,
            logical_lines,
            rows,
            scroll_x,
        }
    }

    fn contains(&self, col: u16, row: u16) -> bool {
        self.rect.width > 0
            && self.rect.height > 0
            && col >= self.rect.x
            && col < self.rect.x.saturating_add(self.rect.width)
            && row >= self.rect.y
            && row < self.rect.y.saturating_add(self.rect.height)
    }

    fn extract(&self, start: (u16, u16), end: (u16, u16)) -> String {
        if self.rows.is_empty() || self.rect.width == 0 || self.rect.height == 0 {
            return String::new();
        }
        let ((start_col, start_row), (end_col, end_row)) = normalize_range(start, end);
        let rel_start_row = start_row.saturating_sub(self.rect.y) as usize;
        let rel_end_row = end_row.saturating_sub(self.rect.y) as usize;
        if rel_start_row >= self.rows.len() {
            return String::new();
        }
        let rel_start_col = start_col.saturating_sub(self.rect.x) as usize;
        let rel_end_col = end_col.saturating_sub(self.rect.x) as usize;
        let last_row = rel_end_row.min(self.rows.len() - 1);

        // (logical_idx, byte_start, byte_end, trim_trailing_spaces)
        let mut segments: Vec<(usize, usize, usize, bool)> = Vec::new();

        for (offset, vrow) in self.rows[rel_start_row..=last_row].iter().enumerate() {
            let y = rel_start_row + offset;
            let logical_text = &self.logical_lines[vrow.logical_idx];
            let slice = &logical_text[vrow.byte_start..vrow.byte_end];
            let row_width = display_width(slice);

            let b_start = if y == rel_start_row {
                let start_vis = self.scroll_x.saturating_add(rel_start_col);
                if start_vis >= row_width {
                    // Started in empty trailing margin on this row.
                    continue;
                }
                vrow.byte_start + col_to_start_byte(slice, start_vis)
            } else {
                vrow.byte_start
            };

            let (b_end, ended_past_text) = if y == rel_end_row {
                let end_vis = self.scroll_x.saturating_add(rel_end_col);
                if end_vis >= row_width {
                    (vrow.byte_end, true)
                } else {
                    (vrow.byte_start + col_to_end_byte(slice, end_vis), false)
                }
            } else {
                (vrow.byte_end, true)
            };

            if let Some(prev) = segments.last_mut().filter(|s| s.0 == vrow.logical_idx) {
                prev.2 = prev.2.max(b_end);
                prev.3 = ended_past_text;
            } else {
                segments.push((vrow.logical_idx, b_start, b_end, ended_past_text));
            }
        }

        let mut out = String::new();
        for (i, (logical_idx, b_start, b_end, trim_trailing)) in segments.into_iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            let slice = &self.logical_lines[logical_idx][b_start..b_end.max(b_start)];
            if trim_trailing {
                out.push_str(slice.trim_end_matches(' '));
            } else {
                out.push_str(slice);
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReleaseOutcome {
    /// Pointer did not drag; caller should handle this as a normal click.
    Click,
    /// User dragged and selected non-empty text to copy.
    Selected(String),
    /// User dragged (or released without matching press), but nothing was copied.
    EmptyDrag,
}

#[derive(Clone, Debug)]
struct ActiveDrag {
    pane_index: usize,
    bounds: Rect,
    anchor: (u16, u16),
    current: (u16, u16),
    dragging: bool,
}

/// Mouse drag-selection state shared by `log_view` and `feedback_view`.
#[derive(Clone, Debug, Default)]
pub(crate) struct TextSelection {
    press_origin: Option<(u16, u16)>,
    active: Option<ActiveDrag>,
}

impl TextSelection {
    pub(crate) fn press(&mut self, col: u16, row: u16, panes: &[SelectablePane]) {
        self.press_origin = Some((col, row));
        self.active = panes
            .iter()
            .enumerate()
            .find(|(_, pane)| pane.contains(col, row))
            .map(|(pane_index, pane)| ActiveDrag {
                pane_index,
                bounds: pane.rect,
                anchor: (col, row),
                current: (col, row),
                dragging: false,
            });
    }

    pub(crate) fn drag(&mut self, col: u16, row: u16) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        let clamped = clamp_point(col, row, active.bounds);
        let was_dragging = active.dragging;
        let prev = active.current;
        active.current = clamped;
        if clamped != active.anchor {
            active.dragging = true;
        }
        active.dragging != was_dragging || (active.dragging && active.current != prev)
    }

    pub(crate) fn release(
        &mut self,
        col: u16,
        row: u16,
        panes: &[SelectablePane],
    ) -> ReleaseOutcome {
        let origin = self.press_origin.take();
        let active = self.active.take();

        if let Some(mut drag) = active {
            let clamped = clamp_point(col, row, drag.bounds);
            if clamped != drag.anchor {
                drag.current = clamped;
                drag.dragging = true;
            }
            if drag.dragging {
                let text = panes
                    .get(drag.pane_index)
                    .map(|pane| pane.extract(drag.anchor, drag.current))
                    .unwrap_or_default();
                return if text.is_empty() {
                    ReleaseOutcome::EmptyDrag
                } else {
                    ReleaseOutcome::Selected(text)
                };
            }
            return ReleaseOutcome::Click;
        }

        if origin == Some((col, row)) {
            ReleaseOutcome::Click
        } else {
            ReleaseOutcome::EmptyDrag
        }
    }

    /// Cancel any in-progress press or drag. Returns `true` if a visible
    /// highlight was cleared and the caller should redraw.
    pub(crate) fn clear(&mut self) -> bool {
        let was_dragging = self.is_dragging();
        self.press_origin = None;
        self.active = None;
        was_dragging
    }

    pub(crate) fn is_active(&self) -> bool {
        self.press_origin.is_some() || self.active.is_some()
    }

    pub(crate) fn is_dragging(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.dragging)
    }

    pub(crate) fn highlight(&self, buf: &mut Buffer) {
        let Some(active) = self.active.as_ref().filter(|a| a.dragging) else {
            return;
        };
        let bounds = active.bounds;
        if bounds.width == 0 || bounds.height == 0 {
            return;
        }
        let ((start_col, start_row), (end_col, end_row)) =
            normalize_range(active.anchor, active.current);
        let right_edge = bounds.x.saturating_add(bounds.width).saturating_sub(1);
        for row in start_row..=end_row {
            let col_start = if row == start_row {
                start_col
            } else {
                bounds.x
            };
            let col_end = if row == end_row { end_col } else { right_edge };
            for col in col_start..=col_end {
                if let Some(cell) = buf.cell_mut((col, row)) {
                    cell.modifier.toggle(Modifier::REVERSED);
                }
            }
        }
    }
}

pub(crate) fn format_copied_status(text: &str) -> String {
    let chars = text.chars().count();
    let lines = text.lines().count();
    if lines > 1 {
        format!("Copied {lines} lines ({chars} chars) to clipboard.")
    } else if chars == 1 {
        "Copied 1 char to clipboard.".into()
    } else {
        format!("Copied {chars} chars to clipboard.")
    }
}

fn clamp_point(col: u16, row: u16, bounds: Rect) -> (u16, u16) {
    let max_x = bounds.x.saturating_add(bounds.width).saturating_sub(1);
    let max_y = bounds.y.saturating_add(bounds.height).saturating_sub(1);
    (col.clamp(bounds.x, max_x), row.clamp(bounds.y, max_y))
}

fn normalize_range(a: (u16, u16), b: (u16, u16)) -> ((u16, u16), (u16, u16)) {
    if (a.1, a.0) <= (b.1, b.0) {
        (a, b)
    } else {
        (b, a)
    }
}

fn char_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

fn col_to_start_byte(slice: &str, target_col: usize) -> usize {
    let mut cur_col = 0usize;
    for (byte_idx, ch) in slice.char_indices() {
        let w = char_width(ch);
        if w == 0 {
            continue;
        }
        if cur_col + w > target_col {
            return byte_idx;
        }
        cur_col += w;
    }
    slice.len()
}

fn col_to_end_byte(slice: &str, target_col: usize) -> usize {
    let mut cur_col = 0usize;
    let mut last_end = 0usize;
    let mut chars = slice.char_indices().peekable();
    while let Some((byte_idx, ch)) = chars.next() {
        let w = char_width(ch);
        if w == 0 {
            if last_end == byte_idx {
                last_end = byte_idx + ch.len_utf8();
            }
            continue;
        }
        if cur_col > target_col {
            break;
        }
        last_end = byte_idx + ch.len_utf8();
        cur_col += w;
        // Include any trailing zero-width combining marks attached to this character.
        while let Some(&(next_idx, next_ch)) = chars.peek() {
            if char_width(next_ch) == 0 {
                last_end = next_idx + next_ch.len_utf8();
                chars.next();
            } else {
                break;
            }
        }
    }
    last_end
}

fn slice_styled_line(
    logical_text: &str,
    span_ranges: &[(Range<usize>, Style)],
    start: usize,
    end: usize,
) -> Line<'static> {
    if start >= end {
        return Line::default();
    }
    let mut spans = Vec::new();
    for (range, style) in span_ranges {
        if range.end <= start {
            continue;
        }
        if range.start >= end {
            break;
        }
        let s = range.start.max(start);
        let e = range.end.min(end);
        if s < e {
            spans.push(Span::styled(logical_text[s..e].to_owned(), *style));
        }
    }
    Line::from(spans)
}

#[derive(Clone, Copy)]
struct Token {
    start: usize,
    end: usize,
    width: usize,
    is_ws: bool,
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut iter = text.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        if ch.is_whitespace() {
            tokens.push(Token {
                start,
                end: start + ch.len_utf8(),
                width: char_width(ch),
                is_ws: true,
            });
        } else {
            let mut end = start + ch.len_utf8();
            let mut width = char_width(ch);
            while let Some(&(next_idx, next_ch)) = iter.peek() {
                if next_ch.is_whitespace() {
                    break;
                }
                end = next_idx + next_ch.len_utf8();
                width += char_width(next_ch);
                iter.next();
            }
            tokens.push(Token {
                start,
                end,
                width,
                is_ws: false,
            });
        }
    }
    tokens
}

fn wrap_text_ranges(text: &str, max_w: usize) -> Vec<Range<usize>> {
    let tokens = tokenize(text);
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut row_start = 0usize;
    let mut row_end = 0usize;
    let mut last_non_ws_end = 0usize;
    let mut row_has_non_ws = false;
    let mut col = 0usize;

    for tok in tokens {
        if col == 0 {
            row_start = tok.start;
            row_end = tok.start;
            last_non_ws_end = tok.start;
            row_has_non_ws = false;
        }

        if col + tok.width <= max_w {
            row_end = tok.end;
            col += tok.width;
            if !tok.is_ws {
                row_has_non_ws = true;
                last_non_ws_end = tok.end;
            }
            continue;
        }

        // Token does not fit on the remaining space of the current row.
        if tok.is_ws {
            // Flush current row and consume this breaking whitespace character.
            let flush_end = if row_has_non_ws {
                last_non_ws_end
            } else {
                row_end
            };
            out.push(row_start..flush_end);
            row_start = tok.end;
            row_end = tok.end;
            last_non_ws_end = tok.end;
            row_has_non_ws = false;
            col = 0;
            continue;
        }

        // Non-whitespace token does not fit on the current row.
        if row_has_non_ws {
            out.push(row_start..last_non_ws_end);
            row_start = tok.start;
            row_end = tok.start;
            last_non_ws_end = tok.start;
            row_has_non_ws = false;
            col = 0;

            if tok.width <= max_w {
                row_end = tok.end;
                col = tok.width;
                row_has_non_ws = true;
                last_non_ws_end = tok.end;
                continue;
            }
        }

        // Hard-break a word wider than `max_w` (or fill after leading indent).
        for (rel_idx, ch) in text[tok.start..tok.end].char_indices() {
            let b_start = tok.start + rel_idx;
            let b_end = b_start + ch.len_utf8();
            let w = char_width(ch);
            if w > 0 && col > 0 && col + w > max_w {
                out.push(row_start..row_end);
                row_start = b_start;
                col = 0;
            }
            row_end = b_end;
            col += w;
            row_has_non_ws = true;
            last_non_ws_end = b_end;
        }
    }

    if row_end > row_start || out.is_empty() {
        out.push(row_start..row_end);
    }
    out
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;

    fn pane_from_wrapped(rect: Rect, lines: Vec<Line<'static>>, scroll_y: usize) -> SelectablePane {
        let wrapped = WrappedLines::wrap(&lines, rect.width);
        SelectablePane::from_wrapped(rect, &wrapped, scroll_y)
    }

    #[test]
    fn wrapped_prose_rejoins_logical_line_and_preserves_space() {
        let rect = Rect::new(2, 4, 20, 6);
        let lines = vec![Line::from(
            "  Please rename foo_bar to baz_qux because it is clearer.",
        )];
        let wrapped = WrappedLines::wrap(&lines, rect.width);
        assert!(wrapped.len() >= 3);

        let panes = vec![SelectablePane::from_wrapped(rect, &wrapped, 0)];
        let last_row = rect.y + wrapped.len() as u16 - 1;
        let mut sel = TextSelection::default();
        // Select from 'P' (col 4 = rect.x + 2) on row 0 to end of the last wrapped row.
        sel.press(4, 4, &panes);
        assert!(sel.drag(rect.x + rect.width - 1, last_row));
        let outcome = sel.release(rect.x + rect.width - 1, last_row, &panes);
        assert_eq!(
            outcome,
            ReleaseOutcome::Selected(
                "Please rename foo_bar to baz_qux because it is clearer.".into()
            )
        );
    }

    #[test]
    fn wrapped_long_url_rejoins_without_inserting_spaces_or_newlines() {
        let rect = Rect::new(0, 0, 16, 6);
        let url = "https://github.com/org/repo/pull/42/files#diff-12345";
        let lines = vec![Line::from(format!("  {url}"))];
        let panes = vec![pane_from_wrapped(rect, lines, 0)];

        let mut sel = TextSelection::default();
        sel.press(2, 0, &panes);
        sel.drag(15, 3);
        let outcome = sel.release(15, 3, &panes);
        assert_eq!(outcome, ReleaseOutcome::Selected(url.into()));
    }

    #[test]
    fn multi_paragraph_selection_preserves_blank_lines_between_logical_lines() {
        let rect = Rect::new(0, 0, 18, 10);
        let lines = vec![
            Line::from("  First paragraph wraps here."),
            Line::from(""),
            Line::from("  Second paragraph."),
        ];
        let wrapped = WrappedLines::wrap(&lines, rect.width);
        let panes = vec![SelectablePane::from_wrapped(rect, &wrapped, 0)];
        let last_row = (wrapped.len() - 1) as u16;

        let mut sel = TextSelection::default();
        sel.press(2, 0, &panes);
        sel.drag(17, last_row);
        assert_eq!(
            sel.release(17, last_row, &panes),
            ReleaseOutcome::Selected("First paragraph wraps here.\n\n  Second paragraph.".into())
        );
    }

    #[test]
    fn reverse_drag_extracts_same_text_as_forward_drag() {
        let rect = Rect::new(5, 3, 30, 3);
        let lines = vec![Line::from("alpha beta gamma")];
        let panes = vec![SelectablePane::from_lines(rect, &lines, 0)];

        let mut sel = TextSelection::default();
        // Drag right-to-left over "beta" (cols 6..=9 relative -> 11..=14 screen).
        sel.press(14, 3, &panes);
        assert!(sel.drag(11, 3));
        assert_eq!(
            sel.release(11, 3, &panes),
            ReleaseOutcome::Selected("beta".into())
        );
    }

    #[test]
    fn horizontal_scroll_maps_screen_columns_to_scrolled_logical_columns() {
        let rect = Rect::new(0, 1, 20, 4);
        let lines = vec![
            Line::from("│  abc12345 stefan/my-branch fix timeout"),
            Line::from("│  def67890 stefan/other add tests"),
        ];
        // Horizontal scroll by 3 display columns ("│  " = 1 + 1 + 1 = 3 cols).
        let panes = vec![SelectablePane::from_lines(rect, &lines, 3)];

        let mut sel = TextSelection::default();
        sel.press(0, 1, &panes);
        sel.drag(7, 1);
        assert_eq!(
            sel.release(7, 1, &panes),
            ReleaseOutcome::Selected("abc12345".into())
        );
    }

    #[test]
    fn drag_clamps_to_origin_pane_and_ignores_adjacent_panes() {
        let top = SelectablePane::from_lines(
            Rect::new(1, 1, 20, 2),
            &[Line::from("top line one"), Line::from("top line two")],
            0,
        );
        let bottom =
            SelectablePane::from_lines(Rect::new(1, 4, 20, 2), &[Line::from("bottom line")], 0);
        let panes = vec![top, bottom];

        let mut sel = TextSelection::default();
        sel.press(1, 1, &panes);
        // Drag far below into the bottom pane and past the right border.
        sel.drag(50, 10);
        assert_eq!(
            sel.release(50, 10, &panes),
            ReleaseOutcome::Selected("top line one\ntop line two".into())
        );
    }

    #[test]
    fn click_without_drag_returns_click_and_drag_back_to_anchor_suppresses_click() {
        let panes = vec![SelectablePane::from_lines(
            Rect::new(0, 0, 20, 2),
            &[Line::from("clickable text")],
            0,
        )];

        let mut sel = TextSelection::default();
        sel.press(3, 0, &panes);
        assert_eq!(sel.release(3, 0, &panes), ReleaseOutcome::Click);

        // Drag away and back to anchor: must NOT trigger Click.
        sel.press(3, 0, &panes);
        assert!(sel.drag(8, 0));
        assert!(sel.drag(3, 0));
        assert_eq!(
            sel.release(3, 0, &panes),
            ReleaseOutcome::Selected("c".into())
        );
    }

    #[test]
    fn wide_unicode_characters_map_by_display_column() {
        let panes = vec![SelectablePane::from_lines(
            Rect::new(0, 0, 20, 1),
            &[Line::from("a界b")],
            0,
        )];
        // 'a' at col 0, '界' at cols 1..3, 'b' at col 3.
        let mut sel = TextSelection::default();
        sel.press(1, 0, &panes);
        sel.drag(3, 0);
        assert_eq!(
            sel.release(3, 0, &panes),
            ReleaseOutcome::Selected("界b".into())
        );
    }

    #[test]
    fn wrapped_lines_preserve_span_styles_across_wrap_breaks() {
        let style = Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD);
        let lines = vec![Line::from(vec![
            Span::raw("  "),
            Span::styled("very_long_styled_identifier", style),
        ])];
        let wrapped = WrappedLines::wrap(&lines, 12);
        assert_eq!(wrapped.len(), 3);
        // Every continuation row retains the Green + BOLD style.
        for row in &wrapped.visual_lines()[1..] {
            assert!(!row.spans.is_empty());
            assert_eq!(row.spans[0].style, style);
        }
    }

    #[test]
    fn visible_links_projects_wrapped_url_across_multiple_rows_with_shared_id() {
        let url = "https://github.com/org/repo/pull/42/files";
        let text = format!("  {url}");
        let lines = vec![Line::from(text.clone())];
        let links = vec![LinkRange {
            line: 0,
            bytes: 2..text.len(),
            url: url.to_owned(),
        }];
        let rect = Rect::new(3, 5, 16, 4);
        let wrapped = WrappedLines::wrap(&lines, rect.width);
        let projected = wrapped.visible_links(rect, 0, &links);
        assert_eq!(projected.len(), 3);
        assert!(projected.iter().all(|v| v.id == 0 && v.url == url));
        assert_eq!(projected[0].rect, Rect::new(5, 5, 14, 1));
        assert_eq!(projected[1].rect, Rect::new(3, 6, 16, 1));
        assert_eq!(projected[2].rect, Rect::new(3, 7, 11, 1));
    }
}
