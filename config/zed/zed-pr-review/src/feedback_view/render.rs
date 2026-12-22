use std::fs;
use std::path::Path;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::feedback::{self, FeedbackDraft, IndexedThread};
use crate::github::Client;
use crate::highlight::highlight_code_line;
use crate::log_data::is_valid_pr_url;
use crate::markdown::{LinkRange, render_markdown_with_links};
use crate::model::{Comment, PrLink};
use crate::tui::plain_status;
use crate::tui_select::{SelectablePane, TextSelection, VisualLink, WrappedLines};

use super::state::{
    AppState, FocusTarget, HitAction, HitRegion, ListItem, PendingAction, SelectedItem,
    SnippetLine, short_change_id,
};

const SNIPPET_CONTEXT: usize = 4;
const MIN_LIST_ROWS: u16 = 3;
const MAX_LIST_ROWS: u16 = 5;

pub(super) fn split_body_layout(body_area: Rect, row_count: usize) -> [Rect; 2] {
    let desired_inner = (row_count as u16).clamp(MIN_LIST_ROWS, MAX_LIST_ROWS);
    let max_list_height = body_area.height.saturating_sub(6).max(3);
    let list_height = desired_inner.saturating_add(2).min(max_list_height);
    Layout::vertical([Constraint::Length(list_height), Constraint::Min(1)]).areas(body_area)
}

pub(super) fn format_location(path: &str, line: Option<u32>) -> String {
    match line {
        Some(l) => format!("{path}:{l}"),
        None => path.to_owned(),
    }
}

pub(super) fn build_title_bar(
    app: &AppState,
    title_area: Rect,
) -> (Line<'static>, Option<HitRegion>) {
    let staged_replies = app.all_drafts().filter(|d| d.has_reply()).count();
    let staged_resolves = app.all_drafts().filter(|d| d.resolve).count();
    let bold = Style::default().add_modifier(Modifier::BOLD);

    let pr_title = if let Some(pr) = app.review_pr() {
        let comment_count = app.review_comments().len();
        Some((
            " PR Review ",
            PrLink {
                number: pr.number,
                url: pr.url.clone(),
            },
            format!(
                " · {} staged comment{}, {} repl{}, {} resolve{} · Ctrl-Shift-X to publish ",
                comment_count,
                if comment_count == 1 { "" } else { "s" },
                staged_replies,
                if staged_replies == 1 { "y" } else { "ies" },
                staged_resolves,
                if staged_resolves == 1 { "" } else { "s" },
            ),
        ))
    } else if !app.show_whole_stack
        && app.current_change_id.is_some()
        && let Some(group) = app.active_group()
    {
        Some((
            " PR ",
            PrLink {
                number: group.pr_number,
                url: group.pr_url.clone(),
            },
            format!(
                " ({}) · {} staged repl{}, {} resolve{} · Ctrl-Shift-X to publish ",
                plain_status(&group.bookmark),
                staged_replies,
                if staged_replies == 1 { "y" } else { "ies" },
                staged_resolves,
                if staged_resolves == 1 { "" } else { "s" },
            ),
        ))
    } else {
        None
    };

    if let Some((prefix, link, suffix)) = pr_title {
        let badge = format!("#{}", link.number);
        let clickable = is_valid_pr_url(&link.url);
        let badge_style = if clickable {
            bold.fg(Color::Cyan).add_modifier(Modifier::UNDERLINED)
        } else {
            bold
        };
        let line = Line::from(vec![
            Span::styled(prefix, bold),
            Span::styled(badge.clone(), badge_style),
            Span::styled(suffix, bold),
        ]);
        let hit = if clickable {
            let x = title_area.x.saturating_add(prefix.len() as u16);
            let max_w = title_area
                .x
                .saturating_add(title_area.width)
                .saturating_sub(x);
            let width = (badge.len() as u16).min(max_w);
            (width > 0).then(|| HitRegion {
                rect: Rect::new(x, title_area.y, width, 1),
                action: HitAction::OpenPr(link),
            })
        } else {
            None
        };
        return (line, hit);
    }

    let title = if !app.show_whole_stack
        && let Some(ref cid) = app.current_change_id
    {
        format!(
            " No open PR for @ ({}) · {} staged repl{}, {} resolve{} ",
            short_change_id(cid),
            staged_replies,
            if staged_replies == 1 { "y" } else { "ies" },
            staged_resolves,
            if staged_resolves == 1 { "" } else { "s" },
        )
    } else {
        format!(
            " Stack Feedback · {} staged repl{}, {} resolve{} · Ctrl-Shift-X to publish ",
            staged_replies,
            if staged_replies == 1 { "y" } else { "ies" },
            staged_resolves,
            if staged_resolves == 1 { "" } else { "s" },
        )
    };
    (Line::styled(title, bold), None)
}

pub(super) fn draw(
    frame: &mut Frame,
    client: &Client,
    app: &mut AppState,
    hit_regions: &mut Vec<HitRegion>,
    selection: &TextSelection,
    panes: &mut Vec<SelectablePane>,
    visual_links: &mut Vec<VisualLink>,
) {
    let area = frame.area();
    if area.height < 4 || area.width < 16 {
        return;
    }

    let [title_area, body_area, status_area, help_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);

    let (title_line, title_hit) = build_title_bar(app, title_area);
    frame.render_widget(Paragraph::new(title_line), title_area);
    if let Some(hit) = title_hit {
        if let HitAction::OpenPr(ref link) = hit.action {
            visual_links.push(VisualLink {
                id: usize::MAX,
                rect: hit.rect,
                url: link.url.clone(),
            });
        }
        hit_regions.push(hit);
    }

    let [list_area, detail_area] = split_body_layout(body_area, app.rows.len());

    draw_list(frame, app, list_area, hit_regions, panes);
    draw_detail(
        frame,
        client,
        app,
        detail_area,
        hit_regions,
        panes,
        visual_links,
    );

    frame.render_widget(Paragraph::new(plain_status(&app.status)), status_area);
    let help = if !app.is_review_mode() && app.current_change_id.is_some() {
        "j/k: list · Tab/h/l: focus · Space: trigger · Drag: copy · Cmd-click: open link · o/O: open · r: reply · x: resolve · p: post · a: all · s: stack/PR · f: refresh · q: quit"
    } else {
        "j/k: list · Tab/h/l: focus · Space: trigger · Drag: copy · Cmd-click: open link · o/O: open · r: reply/edit · x: resolve · p: post · a: all · f: refresh · q: quit"
    };
    frame.render_widget(
        Paragraph::new(help).style(Style::default().fg(Color::DarkGray)),
        help_area,
    );
    selection.highlight(frame.buffer_mut());
}

fn draw_list(
    frame: &mut Frame,
    app: &mut AppState,
    area: Rect,
    hit_regions: &mut Vec<HitRegion>,
    panes: &mut Vec<SelectablePane>,
) {
    let block = Block::default().borders(Borders::ALL).title(" Threads ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    if app.rows.is_empty() {
        let empty_msg = if !app.is_review_mode()
            && !app.show_whole_stack
            && let Some(ref cid) = app.current_change_id
        {
            if let Some(group) = app.active_group() {
                format!(
                    "No unresolved feedback threads for PR #{} ({}).\nPress `a` to include resolved threads, `s` to show the whole stack, or `f` to refresh.",
                    group.pr_number,
                    plain_status(&group.bookmark)
                )
            } else {
                format!(
                    "No open PR for current revision ({}).\nMove @ to a bookmarked PR revision, press `s` to show the whole stack, or `f` to refresh.",
                    short_change_id(cid)
                )
            }
        } else {
            "No unresolved feedback threads found.\nPress `a` to include resolved threads or `f` to refresh.".into()
        };
        frame.render_widget(
            Paragraph::new(empty_msg)
                .style(Style::default().fg(Color::DarkGray))
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    }

    let visible_height = inner.height as usize;
    if let Some(sel) = app.selected_row {
        if sel < app.list_scroll {
            app.list_scroll = sel;
        } else if sel >= app.list_scroll + visible_height {
            app.list_scroll = sel + 1 - visible_height;
        }
    }

    let mut visible_lines: Vec<Line<'static>> = Vec::with_capacity(visible_height);
    for (offset, row_idx) in (app.list_scroll..app.rows.len())
        .take(visible_height)
        .enumerate()
    {
        let y = inner.y + offset as u16;
        let row_rect = Rect::new(inner.x, y, inner.width, 1);
        let is_selected = app.selected_row == Some(row_idx);

        match &app.rows[row_idx] {
            ListItem::Header(title) => {
                let line = Line::styled(
                    format!("▸ {title}"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );
                visible_lines.push(line.clone());
                frame.render_widget(Paragraph::new(line), row_rect);
            }
            ListItem::Item(SelectedItem::ReviewComment {
                comment_index,
                comment,
            }) => {
                let preview = compact_preview(&comment.body, 36);
                let base_style = if is_selected {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                };
                let prefix = if is_selected { "› " } else { "  " };
                let mut spans = vec![
                    Span::styled(prefix, base_style),
                    Span::styled(
                        format!("#{} ", comment_index + 1),
                        base_style.fg(Color::Yellow),
                    ),
                    Span::styled(
                        format!("{}:{} ", comment.path, comment.line),
                        base_style.add_modifier(Modifier::BOLD),
                    ),
                ];
                if comment.agent {
                    spans.push(Span::styled("[agent] ", base_style.fg(Color::Magenta)));
                }
                spans.push(Span::styled(preview, base_style.fg(Color::Gray)));
                let line = Line::from(spans);
                visible_lines.push(line.clone());
                frame.render_widget(Paragraph::new(line), row_rect);
                hit_regions.push(HitRegion {
                    rect: row_rect,
                    action: HitAction::SelectRow(row_idx),
                });
            }
            ListItem::Item(SelectedItem::Thread(item)) => {
                let draft = app.draft_for(item.pr_number, &item.thread.id);
                let has_reply = draft.is_some_and(FeedbackDraft::has_reply);
                let staged_resolve = draft.is_some_and(|d| d.resolve);

                let btn_label = if staged_resolve {
                    "[✓Resolve]"
                } else {
                    "[Resolve]"
                };
                let btn_width = btn_label.chars().count() as u16;
                let base_style = if is_selected {
                    Style::default().add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                };

                let loc = format_location(&item.thread.path, item.thread.effective_line());
                let author = item
                    .thread
                    .comments
                    .first()
                    .map(|c| c.author.as_str())
                    .unwrap_or("unknown");

                let mut spans = vec![
                    Span::styled(if is_selected { "› " } else { "  " }, base_style),
                    Span::styled(format!("[{}] ", item.index), base_style.fg(Color::Yellow)),
                    Span::styled(format!("{loc} "), base_style.add_modifier(Modifier::BOLD)),
                    Span::styled(format!("@{author} "), base_style.fg(Color::DarkGray)),
                ];
                if item.thread.is_outdated {
                    spans.push(Span::styled("[outdated] ", base_style.fg(Color::Yellow)));
                }
                if item.thread.is_resolved {
                    spans.push(Span::styled("[resolved] ", base_style.fg(Color::Green)));
                }
                if has_reply {
                    if draft.is_some_and(|d| d.reply_agent) {
                        spans.push(Span::styled(
                            "[agent reply] ",
                            base_style.fg(Color::Magenta),
                        ));
                    } else {
                        spans.push(Span::styled("[reply] ", base_style.fg(Color::Cyan)));
                    }
                }

                let text_width = inner.width.saturating_sub(btn_width + 1);
                let text_rect = Rect::new(inner.x, y, text_width, 1);
                let line = Line::from(spans);
                visible_lines.push(line.clone());
                frame.render_widget(Paragraph::new(line), text_rect);
                hit_regions.push(HitRegion {
                    rect: row_rect,
                    action: HitAction::SelectRow(row_idx),
                });

                if inner.width > btn_width + 4 && !item.thread.is_resolved {
                    let btn_rect = Rect::new(inner.x + inner.width - btn_width, y, btn_width, 1);
                    let btn_style = if staged_resolve {
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::Yellow)
                    };
                    frame.render_widget(
                        Paragraph::new(Span::styled(btn_label, btn_style)),
                        btn_rect,
                    );
                    hit_regions.push(HitRegion {
                        rect: btn_rect,
                        action: HitAction::ToggleRowResolve(row_idx),
                    });
                }
            }
        }
    }
    panes.push(SelectablePane::from_lines(inner, &visible_lines, 0));
}

pub(super) fn render_thread_body_lines(
    item: &IndexedThread,
    draft: Option<&FeedbackDraft>,
) -> (Vec<Line<'static>>, Vec<LinkRange>) {
    let file_ext = Path::new(&item.thread.path)
        .extension()
        .and_then(|e| e.to_str());
    let mut body_lines: Vec<Line<'static>> = Vec::new();
    let mut body_links: Vec<LinkRange> = Vec::new();
    for comment in &item.thread.comments {
        body_lines.push(Line::from(vec![
            Span::styled(
                format!("@{}", comment.author),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  {}", comment.created_at),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
        let offset = body_lines.len();
        let (md_lines, md_links) =
            render_markdown_with_links(&comment.body, "  ", Style::default(), file_ext);
        body_lines.extend(md_lines);
        body_links.extend(md_links.into_iter().map(|mut l| {
            l.line += offset;
            l
        }));
        body_lines.push(Line::from(""));
    }
    if let Some(draft) = draft {
        if draft.has_reply()
            && let Some(reply) = draft.reply_body.as_deref()
        {
            let mut header_spans = vec![Span::styled(
                "Staged Reply (local draft)",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )];
            if draft.reply_agent {
                header_spans.push(Span::styled(
                    " [agent]",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            header_spans.push(Span::styled(
                ":",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ));
            body_lines.push(Line::from(header_spans));
            let offset = body_lines.len();
            let (md_lines, md_links) = render_markdown_with_links(
                reply,
                "  ",
                Style::default().fg(Color::Green),
                file_ext,
            );
            body_lines.extend(md_lines);
            body_links.extend(md_links.into_iter().map(|mut l| {
                l.line += offset;
                l
            }));
            body_lines.push(Line::from(""));
        }
        if draft.resolve {
            body_lines.push(Line::styled(
                "✓ Marked to resolve on publish (Ctrl-Shift-X).",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    (body_lines, body_links)
}

pub(super) fn render_review_comment_body_lines(
    comment_index: usize,
    comment: &Comment,
) -> (Vec<Line<'static>>, Vec<LinkRange>) {
    let file_ext = Path::new(&comment.path)
        .extension()
        .and_then(|e| e.to_str());
    let mut body_lines: Vec<Line<'static>> = Vec::new();
    let mut header_spans = vec![Span::styled(
        format!(
            "Staged Review Comment #{} ({}:{}–{})",
            comment_index + 1,
            comment.path,
            comment.start_line,
            comment.line
        ),
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )];
    if comment.agent {
        header_spans.push(Span::styled(
            " [agent]",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
    }
    header_spans.push(Span::styled(
        ":",
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    ));
    body_lines.push(Line::from(header_spans));
    let offset = body_lines.len();
    let (md_lines, md_links) =
        render_markdown_with_links(&comment.body, "  ", Style::default(), file_ext);
    body_lines.extend(md_lines);
    let body_links = md_links
        .into_iter()
        .map(|mut l| {
            l.line += offset;
            l
        })
        .collect();
    (body_lines, body_links)
}

fn draw_detail(
    frame: &mut Frame,
    client: &Client,
    app: &mut AppState,
    area: Rect,
    hit_regions: &mut Vec<HitRegion>,
    panes: &mut Vec<SelectablePane>,
    visual_links: &mut Vec<VisualLink>,
) {
    let block = Block::default().borders(Borders::ALL).title(" Detail ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height < 3 || inner.width < 10 {
        return;
    }

    if app.selected().is_none() {
        frame.render_widget(
            Paragraph::new("Select a thread to inspect code and comments.")
                .style(Style::default().fg(Color::DarkGray)),
            inner,
        );
        return;
    }

    app.ensure_detail_cache(client);

    let Some(selected) = app.selected() else {
        return;
    };

    let (path, end_line) = match selected {
        SelectedItem::Thread(item) => (item.thread.path.as_str(), item.thread.effective_line()),
        SelectedItem::ReviewComment { comment, .. } => (comment.path.as_str(), Some(comment.line)),
    };

    let snippet_lines = app
        .snippet_cache
        .as_ref()
        .map(|c| c.lines.as_slice())
        .unwrap_or(&[]);
    let max_snippet_height = (inner.height / 2)
        .max(3)
        .min(inner.height.saturating_sub(2));
    let snippet_box_height = u16::try_from(snippet_lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2)
        .min(max_snippet_height)
        .max(3.min(max_snippet_height));

    let [snippet_area, actions_area, comments_area] = Layout::vertical([
        Constraint::Length(snippet_box_height),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(inner);

    // 1. Code snippet box (clickable to open in Zed; focusable with Tab/Space).
    let snippet_focused = app.focus == FocusTarget::Snippet;
    let snippet_title = format!(
        " {} {} ",
        path,
        if snippet_focused {
            "[Space/Click: Open in Zed]"
        } else {
            "(click to open)"
        }
    );
    let snippet_border_style = if snippet_focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let snippet_block = Block::default()
        .borders(Borders::ALL)
        .border_style(snippet_border_style)
        .title(snippet_title);
    let snippet_inner = snippet_block.inner(snippet_area);
    frame.render_widget(snippet_block, snippet_area);

    if snippet_lines.is_empty() {
        frame.render_widget(
            Paragraph::new(" (file preview unavailable — press Space or click to open)")
                .style(Style::default().fg(Color::DarkGray)),
            snippet_inner,
        );
        hit_regions.push(HitRegion {
            rect: snippet_area,
            action: HitAction::OpenSnippetLine(end_line.unwrap_or(1)),
        });
    } else {
        let mut code_lines: Vec<Line<'static>> = Vec::new();
        let mut gutter_width: Option<u16> = None;
        for (idx, sline) in snippet_lines
            .iter()
            .take(snippet_inner.height as usize)
            .enumerate()
        {
            let row_rect = Rect::new(
                snippet_inner.x,
                snippet_inner.y + idx as u16,
                snippet_inner.width,
                1,
            );
            let mut spans = Vec::with_capacity(sline.spans.len() + 2);
            let marker_style = if sline.highlighted {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let gutter = format!(
                "{} {:>4} │ ",
                if sline.highlighted { ">" } else { " " },
                sline.line_no
            );
            let gw = unicode_width::UnicodeWidthStr::width(gutter.as_str()) as u16;
            gutter_width = Some(gutter_width.map_or(gw, |prev| prev.min(gw)));
            spans.push(Span::styled(gutter, marker_style));
            spans.extend(sline.spans.iter().cloned());
            code_lines.push(Line::from(sline.spans.clone()));
            frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
            hit_regions.push(HitRegion {
                rect: row_rect,
                action: HitAction::OpenSnippetLine(sline.line_no),
            });
        }
        if let Some(gw) = gutter_width
            && snippet_inner.width > gw
        {
            let code_rect = Rect::new(
                snippet_inner.x + gw,
                snippet_inner.y,
                snippet_inner.width - gw,
                snippet_inner.height,
            );
            panes.push(SelectablePane::from_lines(code_rect, &code_lines, 0));
        }
    }

    // 2. Action bar (keyboard-focusable via Tab/h/l + Space, and clickable).
    draw_action_bar(frame, app, selected, actions_area, hit_regions);

    // 3. Thread comments / staged reply / review comment body (cached Markdown preview).
    let (body_lines, body_links) = app
        .body_cache
        .as_ref()
        .map(|c| (c.lines.clone(), c.links.clone()))
        .unwrap_or_default();

    let wrapped = WrappedLines::wrap(&body_lines, comments_area.width);
    let total_lines = wrapped.len();
    let max_scroll = total_lines
        .saturating_sub(comments_area.height as usize)
        .min(u16::MAX as usize) as u16;
    app.detail_max_scroll = max_scroll;
    app.detail_scroll = app.detail_scroll.min(max_scroll);

    let projected_links =
        wrapped.visible_links(comments_area, app.detail_scroll as usize, &body_links);
    for link in &projected_links {
        hit_regions.push(HitRegion {
            rect: link.rect,
            action: HitAction::OpenUrl(link.url.clone()),
        });
    }
    visual_links.extend(projected_links);

    panes.push(SelectablePane::from_wrapped(
        comments_area,
        &wrapped,
        app.detail_scroll as usize,
    ));

    frame.render_widget(
        Paragraph::new(Text::from(wrapped.visual_lines().to_vec())).scroll((app.detail_scroll, 0)),
        comments_area,
    );
}

fn draw_action_bar(
    frame: &mut Frame,
    app: &AppState,
    selected: &SelectedItem,
    area: Rect,
    hit_regions: &mut Vec<HitRegion>,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let mut buttons: Vec<(&str, FocusTarget, PendingAction, Color)> = Vec::new();
    match selected {
        SelectedItem::Thread(item) => {
            let draft = app.draft_for(item.pr_number, &item.thread.id);
            let staged_resolve = draft.is_some_and(|d| d.resolve);
            let has_staged = draft.is_some_and(FeedbackDraft::has_staged_work);
            buttons.push((
                "[Open in Zed]",
                FocusTarget::Snippet,
                PendingAction::OpenCode {
                    checkout: false,
                    line_override: None,
                },
                Color::Cyan,
            ));
            buttons.push((
                "[Reply]",
                FocusTarget::PrimaryEdit,
                PendingAction::EditOrReply,
                Color::Green,
            ));
            buttons.push((
                if staged_resolve {
                    "[Unresolve]"
                } else {
                    "[Resolve]"
                },
                FocusTarget::Resolve,
                PendingAction::ToggleResolve,
                Color::Yellow,
            ));
            if has_staged {
                let confirming =
                    app.confirm_post.as_ref() == Some(&(item.pr_number, item.thread.id.clone()));
                buttons.push((
                    if confirming {
                        "[Confirm Post]"
                    } else {
                        "[Post]"
                    },
                    FocusTarget::Post,
                    PendingAction::PostThread,
                    Color::Magenta,
                ));
                buttons.push((
                    "[Clear]",
                    FocusTarget::RemoveOrClear,
                    PendingAction::ClearOrRemove,
                    Color::Red,
                ));
            }
        }
        SelectedItem::ReviewComment { .. } => {
            buttons.push((
                "[Open in Zed]",
                FocusTarget::Snippet,
                PendingAction::OpenCode {
                    checkout: false,
                    line_override: None,
                },
                Color::Cyan,
            ));
            buttons.push((
                "[Edit]",
                FocusTarget::PrimaryEdit,
                PendingAction::EditOrReply,
                Color::Green,
            ));
            buttons.push((
                "[Remove]",
                FocusTarget::RemoveOrClear,
                PendingAction::ClearOrRemove,
                Color::Red,
            ));
        }
    }

    let mut x = area.x;
    for (label, target, action, color) in buttons {
        let width = label.chars().count() as u16;
        if x.saturating_add(width) > area.x.saturating_add(area.width) {
            break;
        }
        let rect = Rect::new(x, area.y, width, 1);
        let style = if app.focus == target {
            Style::default()
                .fg(color)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default().fg(color).add_modifier(Modifier::BOLD)
        };
        frame.render_widget(Paragraph::new(Span::styled(label, style)), rect);
        hit_regions.push(HitRegion {
            rect,
            action: HitAction::Trigger(action),
        });
        x = x.saturating_add(width + 2);
    }
}

pub(super) fn load_code_snippet(
    client: &Client,
    relative_path: &str,
    start_line: Option<u32>,
    end_line: Option<u32>,
    head_sha: Option<&str>,
) -> Vec<SnippetLine> {
    let content = feedback::resolve_open_path(&client.root, relative_path)
        .ok()
        .and_then(|p| fs::read_to_string(p).ok())
        .or_else(|| {
            head_sha
                .filter(|s| !s.is_empty())
                .and_then(|sha| client.blob(sha, relative_path).ok())
                .and_then(|bytes| String::from_utf8(bytes).ok())
        });
    let Some(content) = content else {
        return Vec::new();
    };
    let all_lines: Vec<&str> = content.lines().collect();
    if all_lines.is_empty() {
        return Vec::new();
    }
    let target_end = end_line.unwrap_or(1).clamp(1, all_lines.len() as u32) as usize;
    let target_start = start_line
        .unwrap_or(target_end as u32)
        .clamp(1, target_end as u32) as usize;
    let first = target_start.saturating_sub(SNIPPET_CONTEXT).max(1);
    let last = target_end
        .saturating_add(SNIPPET_CONTEXT)
        .min(all_lines.len());
    let ext = Path::new(relative_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");

    (first..=last)
        .map(|line_no| {
            let highlighted = (target_start..=target_end).contains(&line_no);
            let spans = highlight_code_line(all_lines[line_no - 1], ext);
            SnippetLine {
                line_no: line_no as u32,
                highlighted,
                spans,
            }
        })
        .collect()
}

pub(super) fn compact_preview(body: &str, max_chars: usize) -> String {
    let first_line = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let clean = plain_status(first_line);
    let mut out: String = clean.chars().take(max_chars).collect();
    if clean.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier};

    use super::*;
    use crate::feedback::{FeedbackIndex, IndexedGroup};
    use crate::model::{PullRequest, ReviewThread, ThreadComment};

    use super::super::state::ViewMode;
    use super::super::{ReviewContext, handle_key, handle_mouse};

    fn sample_index() -> FeedbackIndex {
        FeedbackIndex {
            version: feedback::INDEX_VERSION,
            host: "github.com".into(),
            repo: "org/repo".into(),
            groups: vec![IndexedGroup {
                bookmark: "feat-a".into(),
                change_id: "chg1".into(),
                commit_id: "com1".into(),
                pr_number: 10,
                pr_title: "Add feature".into(),
                pr_url: "https://github.com/org/repo/pull/10".into(),
                head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                reviews: vec![],
                threads: vec![
                    ReviewThread {
                        id: "PRRT_1".into(),
                        is_resolved: false,
                        is_outdated: false,
                        is_collapsed: false,
                        path: "src/lib.rs".into(),
                        line: Some(10),
                        original_line: Some(10),
                        start_line: None,
                        diff_side: "RIGHT".into(),
                        comments: vec![ThreadComment {
                            id: "C1".into(),
                            database_id: Some(1),
                            author: "alice".into(),
                            body: "Rename variable".into(),
                            created_at: "2026-01-01T00:00:00Z".into(),
                            url: String::new(),
                        }],
                        pr_number: 10,
                        bookmark: "feat-a".into(),
                        head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                    },
                    ReviewThread {
                        id: "PRRT_2".into(),
                        is_resolved: false,
                        is_outdated: true,
                        is_collapsed: false,
                        path: "src/main.rs".into(),
                        line: None,
                        original_line: Some(25),
                        start_line: None,
                        diff_side: "RIGHT".into(),
                        comments: vec![ThreadComment {
                            id: "C2".into(),
                            database_id: Some(2),
                            author: "bob".into(),
                            body: "Check error case".into(),
                            created_at: "2026-01-01T00:00:00Z".into(),
                            url: String::new(),
                        }],
                        pr_number: 10,
                        bookmark: "feat-a".into(),
                        head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                    },
                ],
            }],
        }
    }

    #[test]
    fn vim_navigation_and_focus_cycling_trigger_active_item_with_space() {
        let mut app = AppState::new(
            sample_index(),
            HashMap::new(),
            ViewMode::OwnStack,
            None,
            false,
        );
        assert_eq!(app.selected_row, Some(1));
        assert_eq!(app.focus, FocusTarget::Snippet);

        let mut pending = None;
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &mut pending
        ));
        assert_eq!(
            pending,
            Some(PendingAction::OpenCode {
                checkout: false,
                line_override: None
            })
        );

        // Move focus to Reply and press Space.
        app.cycle_focus(false);
        assert_eq!(app.focus, FocusTarget::PrimaryEdit);
        pending = None;
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &mut pending,
        );
        assert_eq!(pending, Some(PendingAction::EditOrReply));

        // Move focus to Resolve and press Space.
        app.cycle_focus(false);
        assert_eq!(app.focus, FocusTarget::Resolve);
        pending = None;
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &mut pending,
        );
        assert_eq!(pending, Some(PendingAction::ToggleResolve));

        // j/k moves between threads skipping headers.
        app.move_selection(1);
        assert_eq!(app.selected_row, Some(2));
        app.move_selection(-1);
        assert_eq!(app.selected_row, Some(1));
    }

    #[test]
    fn syntax_highlighter_styles_keywords_strings_and_comments() {
        let spans = highlight_code_line("pub fn hello() -> String { \"hi\" } // note", "rs");
        assert!(
            spans
                .iter()
                .any(|s| s.content == "pub" && s.style.fg == Some(Color::Magenta))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "String" && s.style.fg == Some(Color::Cyan))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "\"hi\"" && s.style.fg == Some(Color::Green))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "// note" && s.style.fg == Some(Color::DarkGray))
        );
    }

    fn multi_pr_index() -> FeedbackIndex {
        let mut index = sample_index();
        index.groups.push(IndexedGroup {
            bookmark: "feat-b".into(),
            change_id: "chg2".into(),
            commit_id: "com2".into(),
            pr_number: 11,
            pr_title: "Follow-up feature".into(),
            pr_url: "https://github.com/org/repo/pull/11".into(),
            head_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            reviews: vec![],
            threads: vec![ReviewThread {
                id: "PRRT_3".into(),
                is_resolved: false,
                is_outdated: false,
                is_collapsed: false,
                path: "src/other.rs".into(),
                line: Some(42),
                original_line: Some(42),
                start_line: None,
                diff_side: "RIGHT".into(),
                comments: vec![ThreadComment {
                    id: "C3".into(),
                    database_id: Some(3),
                    author: "carol".into(),
                    body: "Handle empty input".into(),
                    created_at: "2026-01-02T00:00:00Z".into(),
                    url: String::new(),
                }],
                pr_number: 11,
                bookmark: "feat-b".into(),
                head_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            }],
        });
        index
    }

    #[test]
    fn current_revision_filters_own_stack_and_updates_when_workspace_moves() {
        let index = multi_pr_index();
        let mut app = AppState::new(
            index.clone(),
            HashMap::new(),
            ViewMode::OwnStack,
            Some("chg1".into()),
            false,
        );

        // Initially scoped to PR #10 (chg1): 1 header + 2 threads.
        assert_eq!(app.active_group().map(|g| g.pr_number), Some(10));
        assert_eq!(app.rows.len(), 3);
        assert!(matches!(
            app.selected(),
            Some(SelectedItem::Thread(t)) if t.pr_number == 10 && t.thread.id == "PRRT_1"
        ));

        // Move workspace to PR #11 (chg2): 1 header + 1 thread.
        app.set_current_revision(
            Some("chg2".into()),
            index.clone(),
            ViewMode::OwnStack,
            HashMap::new(),
        );
        assert_eq!(app.active_group().map(|g| g.pr_number), Some(11));
        assert_eq!(app.rows.len(), 2);
        assert!(matches!(
            app.selected(),
            Some(SelectedItem::Thread(t)) if t.pr_number == 11 && t.thread.id == "PRRT_3"
        ));

        // Toggle `s` to show the whole stack: both PR headers + all 3 threads.
        let mut pending = None;
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            &mut pending,
        );
        assert!(app.show_whole_stack);
        assert_eq!(app.rows.len(), 5);
        assert!(matches!(
            app.selected(),
            Some(SelectedItem::Thread(t)) if t.thread.id == "PRRT_3"
        ));

        // Toggle `s` back to current PR, then move to a revision with no open PR.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            &mut pending,
        );
        assert!(!app.show_whole_stack);
        app.set_current_revision(
            Some("unbookmarked1234".into()),
            index,
            ViewMode::OwnStack,
            HashMap::new(),
        );
        assert!(app.active_group().is_none());
        assert!(app.rows.is_empty());
        assert!(app.selected().is_none());
    }

    #[test]
    fn title_bar_exposes_clickable_pr_number_in_review_and_own_pr_modes() {
        let area = Rect::new(0, 0, 120, 1);

        // Own PR mode: " PR " (4 chars) + "#10" (3 chars) at x=4..7.
        let own_app = AppState::new(
            sample_index(),
            HashMap::new(),
            ViewMode::OwnStack,
            Some("chg1".into()),
            false,
        );
        let (line, hit) = build_title_bar(&own_app, area);
        assert_eq!(line.spans[1].content.as_ref(), "#10");
        assert!(
            line.spans[1]
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        let hit = hit.expect("own PR title should have clickable #10");
        assert_eq!(hit.rect, Rect::new(4, 0, 3, 1));
        assert_eq!(
            hit.action,
            HitAction::OpenPr(PrLink {
                number: 10,
                url: "https://github.com/org/repo/pull/10".into(),
            })
        );

        // Review mode: " PR Review " (11 chars) + "#42" (3 chars) at x=11..14.
        let pr = PullRequest {
            host: "github.com".into(),
            repo: "org/repo".into(),
            number: 42,
            url: "https://github.com/org/repo/pull/42".into(),
            title: "Test PR".into(),
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            head_repo: "org/repo".into(),
            head_ref: "feat".into(),
            author: "alice".into(),
            reviewer: "bob".into(),
        };
        let review_app = AppState::new(
            sample_index(),
            HashMap::new(),
            ViewMode::Review {
                ctx: Box::new(ReviewContext {
                    pr,
                    draft_dir: PathBuf::new(),
                }),
                comments: Vec::new(),
            },
            Some("chg1".into()),
            false,
        );
        let (line, hit) = build_title_bar(&review_app, area);
        assert_eq!(line.spans[1].content.as_ref(), "#42");
        assert!(
            line.spans[1]
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        let hit = hit.expect("review title should have clickable #42");
        assert_eq!(hit.rect, Rect::new(11, 0, 3, 1));
        assert_eq!(
            hit.action,
            HitAction::OpenPr(PrLink {
                number: 42,
                url: "https://github.com/org/repo/pull/42".into(),
            })
        );

        // Whole-stack mode has no single PR link in the title bar.
        let mut stack_app = own_app;
        stack_app.show_whole_stack = true;
        let (_, hit) = build_title_bar(&stack_app, area);
        assert!(hit.is_none());
    }

    #[test]
    fn list_layout_stays_compact_and_leaves_space_for_detail() {
        let wide = Rect::new(0, 1, 140, 30);

        // Many rows: capped at 5 inner lines + 2 borders = 7 lines; detail gets 23 lines at full width.
        let [list_many, detail_many] = split_body_layout(wide, 20);
        assert_eq!(list_many, Rect::new(0, 1, 140, 7));
        assert_eq!(detail_many, Rect::new(0, 8, 140, 23));

        // Few rows: minimum 3 inner lines + 2 borders = 5 lines; detail gets 25 lines.
        let [list_few, detail_few] = split_body_layout(wide, 2);
        assert_eq!(list_few, Rect::new(0, 1, 140, 5));
        assert_eq!(detail_few, Rect::new(0, 6, 140, 25));

        // 4 rows: 4 inner lines + 2 borders = 6 lines.
        let [list_four, detail_four] = split_body_layout(wide, 4);
        assert_eq!(list_four, Rect::new(0, 1, 140, 6));
        assert_eq!(detail_four, Rect::new(0, 7, 140, 24));
    }

    #[test]
    fn mouse_scroll_scrolls_detail_content_without_changing_selected_thread() {
        use crossterm::event::{KeyModifiers, MouseEventKind};

        let mut app = AppState::new(
            sample_index(),
            HashMap::new(),
            ViewMode::OwnStack,
            None,
            false,
        );
        app.detail_max_scroll = 8;
        let initial_row = app.selected_row;
        let mut pending = None;
        let mut selection = TextSelection::default();

        handle_mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            KeyModifiers::NONE,
            10,
            10,
            &[],
            &mut selection,
            &[],
            &mut pending,
        );
        assert_eq!(app.selected_row, initial_row);
        assert_eq!(app.detail_scroll, 3);

        // Scrolling past max_scroll clamps at detail_max_scroll.
        handle_mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            KeyModifiers::NONE,
            10,
            10,
            &[],
            &mut selection,
            &[],
            &mut pending,
        );
        handle_mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            KeyModifiers::NONE,
            10,
            10,
            &[],
            &mut selection,
            &[],
            &mut pending,
        );
        assert_eq!(app.selected_row, initial_row);
        assert_eq!(app.detail_scroll, 8);

        // Scrolling up reduces detail_scroll and clamps at 0.
        handle_mouse(
            &mut app,
            MouseEventKind::ScrollUp,
            KeyModifiers::NONE,
            10,
            10,
            &[],
            &mut selection,
            &[],
            &mut pending,
        );
        assert_eq!(app.detail_scroll, 5);
        handle_mouse(
            &mut app,
            MouseEventKind::ScrollUp,
            KeyModifiers::NONE,
            10,
            10,
            &[],
            &mut selection,
            &[],
            &mut pending,
        );
        handle_mouse(
            &mut app,
            MouseEventKind::ScrollUp,
            KeyModifiers::NONE,
            10,
            10,
            &[],
            &mut selection,
            &[],
            &mut pending,
        );
        assert_eq!(app.detail_scroll, 0);
        assert_eq!(app.selected_row, initial_row);
    }

    #[test]
    fn mouse_drag_in_feedback_view_copies_wrapped_text_and_click_still_triggers_hit_region() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

        let mut app = AppState::new(
            sample_index(),
            HashMap::new(),
            ViewMode::OwnStack,
            None,
            false,
        );
        let comments_rect = Rect::new(2, 10, 22, 6);
        let lines = vec![Line::from(
            "  Please rename foo_bar to baz_qux for clarity.",
        )];
        let wrapped = WrappedLines::wrap(&lines, comments_rect.width);
        let panes = vec![SelectablePane::from_wrapped(comments_rect, &wrapped, 0)];
        let hit_regions = vec![
            HitRegion {
                rect: Rect::new(2, 2, 20, 1),
                action: HitAction::SelectRow(2),
            },
            HitRegion {
                rect: Rect::new(4, 10, 10, 1),
                action: HitAction::OpenUrl("https://example.com/docs".into()),
            },
        ];
        let mut selection = TextSelection::default();
        let mut pending = None;

        // Drag across wrapped rows in the comments pane.
        handle_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            KeyModifiers::NONE,
            4,
            10,
            &hit_regions,
            &mut selection,
            &panes,
            &mut pending,
        );
        handle_mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            KeyModifiers::NONE,
            23,
            12,
            &hit_regions,
            &mut selection,
            &panes,
            &mut pending,
        );
        let outcome = handle_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            KeyModifiers::NONE,
            23,
            12,
            &hit_regions,
            &mut selection,
            &panes,
            &mut pending,
        );
        assert_eq!(
            outcome.copy_text.as_deref(),
            Some("Please rename foo_bar to baz_qux for clarity.")
        );
        assert_eq!(outcome.open_url, None);

        // Plain click on a comment link does NOT open the browser.
        handle_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            KeyModifiers::NONE,
            5,
            10,
            &hit_regions,
            &mut selection,
            &panes,
            &mut pending,
        );
        let plain_click = handle_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            KeyModifiers::NONE,
            5,
            10,
            &hit_regions,
            &mut selection,
            &panes,
            &mut pending,
        );
        assert_eq!(plain_click.open_url, None);

        // Cmd-click (SUPER) or Ctrl-click (CONTROL) on a comment link opens it.
        for modifier in [KeyModifiers::SUPER, KeyModifiers::CONTROL] {
            handle_mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                modifier,
                5,
                10,
                &hit_regions,
                &mut selection,
                &panes,
                &mut pending,
            );
            let mod_click = handle_mouse(
                &mut app,
                MouseEventKind::Up(MouseButton::Left),
                modifier,
                5,
                10,
                &hit_regions,
                &mut selection,
                &panes,
                &mut pending,
            );
            assert_eq!(
                mod_click.open_url.as_deref(),
                Some("https://example.com/docs")
            );
        }

        // Single click on a hit region outside panes still activates on mouse-up.
        handle_mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            KeyModifiers::NONE,
            5,
            2,
            &hit_regions,
            &mut selection,
            &panes,
            &mut pending,
        );
        handle_mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            KeyModifiers::NONE,
            5,
            2,
            &hit_regions,
            &mut selection,
            &panes,
            &mut pending,
        );
        assert_eq!(app.selected_row, Some(2));
    }

    #[test]
    fn post_thread_requires_confirmation_and_supports_cancel() {
        let mut app = AppState::new(
            sample_index(),
            HashMap::new(),
            ViewMode::OwnStack,
            None,
            false,
        );
        // Without a staged draft, pressing `p` does not arm confirmation or trigger post.
        let mut pending = None;
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            &mut pending
        ));
        assert!(app.confirm_post.is_none());
        assert!(pending.is_none());

        // Stage a reply on PRRT_1.
        app.insert_draft(FeedbackDraft {
            version: 1,
            host: "github.com".into(),
            repo: "org/repo".into(),
            pr_number: 10,
            bookmark: "feat-a".into(),
            thread_id: "PRRT_1".into(),
            path: "src/lib.rs".into(),
            line: Some(10),
            baseline_comment_ids: vec!["C1".into()],
            reply_body: Some("Fixed!".into()),
            reply_agent: false,
            resolve: false,
            attempt: None,
            retry_history: Vec::new(),
            submitted: None,
        });

        // Pressing `p` arms confirmation; pressing `n` cancels without quitting.
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            &mut pending
        ));
        assert_eq!(app.confirm_post, Some((10, "PRRT_1".into())));
        assert!(pending.is_none());

        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &mut pending
        ));
        assert!(app.confirm_post.is_none());
        assert!(pending.is_none());

        // Pressing `p` then `y` triggers PendingAction::PostThread.
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            &mut pending
        ));
        assert_eq!(app.confirm_post, Some((10, "PRRT_1".into())));
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &mut pending
        ));
        assert!(app.confirm_post.is_none());
        assert_eq!(pending, Some(PendingAction::PostThread));
    }
}
