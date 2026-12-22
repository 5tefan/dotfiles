//! Interactive TUI (`ctrl-shift-f`) for viewing and acting on PR feedback.
//!
//! Dual-purpose:
//! - On your own stack: shows GitHub review threads grouped by revision/bookmark
//!   with local reply drafting and local resolve toggling.
//! - On a `review/pr-*` review stack: shows your staged inline review comments
//!   alongside existing GitHub review threads on that PR.

mod render;
mod state;
mod watch;

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::feedback::{self, FeedbackIndex};
use crate::github::Client;
use crate::log_view::{open_url_in_browser, open_web_url_in_browser};
use crate::message::review_summary;
use crate::model::{Comment, PullRequest};
use crate::review_stack;
use crate::store::Store;
use crate::tui::{Screen, copy_to_clipboard, plain_status};
use crate::tui_select::{
    ReleaseOutcome, SelectablePane, TextSelection, VisualLink, emit_osc8_hyperlinks,
    format_copied_status,
};

pub use state::FocusTarget;

use render::{compact_preview, draw, format_location};
use state::{
    AppState, HitAction, HitRegion, PendingAction, SelectedItem, ViewMode, load_nested_draft_map,
    load_review_comments,
};
use watch::{WatchCoordinator, WatchReply};

#[derive(Clone, Debug)]
pub struct ReviewContext {
    pub pr: PullRequest,
    pub draft_dir: PathBuf,
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    client: &Client,
    state_dir: &Path,
    feedback_dir: &Path,
    initial_index: FeedbackIndex,
    review_ctx: Option<ReviewContext>,
    initial_change_id: Option<String>,
    explicit_pr: Option<&str>,
    revset: Option<&str>,
    include_all: bool,
    mut edit_fn: impl FnMut(&Store, &str, &str) -> Result<String>,
) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        print_plain_summary(&initial_index, feedback_dir, include_all);
        return Ok(());
    }

    let follow_current = explicit_pr.is_none() && revset.is_none();
    let current_change_id = if follow_current {
        initial_change_id.or_else(|| {
            review_stack::current_revision_readonly(&client.root)
                .ok()
                .map(|r| r.change_id)
        })
    } else {
        None
    };

    let review_comments = match &review_ctx {
        Some(ctx) => load_review_comments(&ctx.draft_dir, &ctx.pr).unwrap_or_default(),
        None => Vec::new(),
    };
    let mode = ViewMode::from_review(review_ctx, review_comments);
    let drafts = load_nested_draft_map(feedback_dir);
    let mut app = AppState::new(
        initial_index,
        drafts,
        mode,
        current_change_id.clone(),
        include_all,
    );

    let mut active_client = client.clone();
    let mut watch = if follow_current {
        WatchCoordinator::spawn(
            client.clone(),
            state_dir.to_owned(),
            feedback_dir.to_owned(),
            current_change_id,
            &app.index,
            app.review_context(),
        )
    } else {
        WatchCoordinator::disabled()
    };

    let mut screen = Some(Screen::enter().context("Cannot enter the feedback viewer")?);
    let mut terminal = Some(Terminal::new(CrosstermBackend::new(io::stdout()))?);
    if let Some(term) = terminal.as_mut() {
        term.clear()?;
    }

    let mut hit_regions: Vec<HitRegion> = Vec::new();
    let mut panes: Vec<SelectablePane> = Vec::new();
    let mut visual_links: Vec<VisualLink> = Vec::new();
    let mut selection = TextSelection::default();
    let mut dirty = true;

    loop {
        if screen
            .as_ref()
            .is_some_and(|s| s.stopped.load(Ordering::Relaxed))
        {
            break;
        }

        for reply in watch.poll_replies() {
            match reply {
                WatchReply::Switching {
                    change_id,
                    client: next_client,
                    mode,
                    drafts,
                    status,
                    ..
                } => {
                    if let Some(next) = next_client {
                        active_client = next;
                    }
                    let empty_index = FeedbackIndex {
                        version: feedback::INDEX_VERSION,
                        host: active_client.host.clone(),
                        repo: active_client.repo.clone(),
                        groups: Vec::new(),
                    };
                    app.set_current_revision(Some(change_id), empty_index, mode, drafts);
                    app.status = status;
                    dirty = true;
                }
                WatchReply::Switched {
                    change_id,
                    client: next_client,
                    index,
                    mode,
                    drafts,
                    status,
                    ..
                } => {
                    if let Some(next) = next_client {
                        active_client = next;
                    }
                    app.set_current_revision(Some(change_id), index, mode, drafts);
                    app.status = status;
                    dirty = true;
                }
                WatchReply::DraftsSynced {
                    drafts,
                    review_comments,
                    ..
                } => {
                    if app.sync_drafts(drafts, review_comments) {
                        dirty = true;
                    }
                }
                WatchReply::Error { message, .. } => {
                    app.status = message;
                    dirty = true;
                }
            }
        }

        watch.maybe_schedule_check();

        if dirty && let Some(term) = terminal.as_mut() {
            hit_regions.clear();
            panes.clear();
            visual_links.clear();
            term.draw(|frame| {
                draw(
                    frame,
                    &active_client,
                    &mut app,
                    &mut hit_regions,
                    &selection,
                    &mut panes,
                    &mut visual_links,
                );
            })?;
            emit_osc8_hyperlinks(term.current_buffer_mut(), &visual_links)?;
            dirty = false;
        }

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }

        let mut pending: Option<PendingAction> = None;
        let mut mouse_outcome = MouseOutcome::default();
        match event::read()? {
            Event::Resize(_, _) => {
                selection.clear();
                dirty = true;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                selection.clear();
                if handle_key(&mut app, key, &mut pending) {
                    break;
                }
                dirty = true;
            }
            Event::Mouse(mouse) => {
                mouse_outcome = handle_mouse(
                    &mut app,
                    mouse.kind,
                    mouse.modifiers,
                    mouse.column,
                    mouse.row,
                    &hit_regions,
                    &mut selection,
                    &panes,
                    &mut pending,
                );
                dirty = true;
            }
            _ => {}
        }

        if let Some(text) = mouse_outcome.copy_text {
            app.status = match copy_to_clipboard(&text) {
                Ok(()) => format_copied_status(&text),
                Err(error) => format!("Cannot copy selection: {error:#}"),
            };
            dirty = true;
        }
        if let Some(url) = mouse_outcome.open_url {
            app.status = match open_web_url_in_browser(&url) {
                Ok(()) => format!("Opened {url} in browser."),
                Err(error) => format!("Cannot open link: {error:#}"),
            };
            dirty = true;
        }

        if let Some(action) = pending {
            if matches!(action, PendingAction::Refresh) && watch.has_worker() {
                if watch.request_force_refresh() {
                    app.status = "Refreshing from GitHub…".into();
                }
                dirty = true;
                continue;
            }

            let checked_out = matches!(action, PendingAction::OpenCode { checkout: true, .. });
            let needs_terminal_suspend = matches!(action, PendingAction::EditOrReply);
            if needs_terminal_suspend {
                selection.clear();
                drop(terminal.take());
                drop(screen.take());
            }

            watch.bump_generation();
            let outcome = execute_action(
                &active_client,
                feedback_dir,
                &mut app,
                explicit_pr,
                revset,
                action,
                &mut edit_fn,
            );
            match outcome {
                Ok(msg) => app.status = msg,
                Err(err) => app.status = format!("Error: {err:#}"),
            }

            if checked_out {
                watch.schedule_immediate_check();
            }

            if needs_terminal_suspend {
                screen = Some(Screen::enter().context("Cannot re-enter the feedback viewer")?);
                let mut term = Terminal::new(CrosstermBackend::new(io::stdout()))?;
                term.clear()?;
                terminal = Some(term);
            }
            dirty = true;
        }
    }

    drop(terminal);
    drop(screen);
    Ok(())
}

fn handle_key(app: &mut AppState, key: KeyEvent, pending: &mut Option<PendingAction>) -> bool {
    if app.confirm_post.is_some() {
        if key.kind == KeyEventKind::Press {
            match key.code {
                KeyCode::Char('y' | 'Y') => {
                    app.confirm_post = None;
                    *pending = Some(PendingAction::PostThread);
                }
                _ => {
                    app.confirm_post = None;
                    app.status = "Cancelled posting to GitHub.".into();
                }
            }
        }
        return false;
    }

    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => return true,
        KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => return true,
        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
        KeyCode::PageDown => app.scroll_detail(5),
        KeyCode::PageUp => app.scroll_detail(-5),
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.scroll_detail(5);
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.scroll_detail(-5);
        }
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => app.cycle_focus(false),
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => app.cycle_focus(true),
        KeyCode::Char(' ') | KeyCode::Enter if key.kind == KeyEventKind::Press => {
            if app.focus == FocusTarget::Post {
                *pending = app.request_post_selected();
            } else {
                *pending = app.focus_action();
            }
        }
        KeyCode::Char('o') if key.kind == KeyEventKind::Press => {
            *pending = Some(PendingAction::OpenCode {
                checkout: false,
                line_override: None,
            });
        }
        KeyCode::Char('O') if key.kind == KeyEventKind::Press => {
            *pending = Some(PendingAction::OpenCode {
                checkout: true,
                line_override: None,
            });
        }
        KeyCode::Char('r') | KeyCode::Char('e') if key.kind == KeyEventKind::Press => {
            *pending = Some(PendingAction::EditOrReply);
        }
        KeyCode::Char('x') if key.kind == KeyEventKind::Press => {
            *pending = Some(PendingAction::ToggleResolve);
        }
        KeyCode::Char('p') if key.kind == KeyEventKind::Press => {
            *pending = app.request_post_selected();
        }
        KeyCode::Char('c') | KeyCode::Char('d') if key.kind == KeyEventKind::Press => {
            *pending = Some(PendingAction::ClearOrRemove);
        }
        KeyCode::Char('a') if key.kind == KeyEventKind::Press => {
            app.include_all = !app.include_all;
            let keep = match app.selected() {
                Some(SelectedItem::Thread(t)) => Some(t.thread.id.clone()),
                _ => None,
            };
            app.rebuild_rows(keep.as_deref());
            app.status = if app.include_all {
                "Showing all threads (including resolved)".into()
            } else {
                "Showing unresolved threads".into()
            };
        }
        KeyCode::Char('s')
            if key.kind == KeyEventKind::Press
                && !app.is_review_mode()
                && app.current_change_id.is_some() =>
        {
            app.show_whole_stack = !app.show_whole_stack;
            let keep = match app.selected() {
                Some(SelectedItem::Thread(t)) => Some(t.thread.id.clone()),
                _ => None,
            };
            app.rebuild_rows(keep.as_deref());
            app.status = if app.show_whole_stack {
                "Showing feedback for the whole stack".into()
            } else {
                "Showing feedback for the current PR".into()
            };
        }
        KeyCode::Char('f') if key.kind == KeyEventKind::Press => {
            *pending = Some(PendingAction::Refresh);
        }
        _ => {}
    }
    false
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct MouseOutcome {
    pub(super) copy_text: Option<String>,
    pub(super) open_url: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn handle_mouse(
    app: &mut AppState,
    kind: MouseEventKind,
    modifiers: KeyModifiers,
    col: u16,
    row: u16,
    regions: &[HitRegion],
    selection: &mut TextSelection,
    panes: &[SelectablePane],
    pending: &mut Option<PendingAction>,
) -> MouseOutcome {
    match kind {
        MouseEventKind::Down(MouseButton::Left) => {
            selection.press(col, row, panes);
            MouseOutcome::default()
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            selection.drag(col, row);
            MouseOutcome::default()
        }
        MouseEventKind::Up(MouseButton::Left) => match selection.release(col, row, panes) {
            ReleaseOutcome::Selected(text) => MouseOutcome {
                copy_text: Some(text),
                open_url: None,
            },
            ReleaseOutcome::EmptyDrag => MouseOutcome::default(),
            ReleaseOutcome::Click => MouseOutcome {
                copy_text: None,
                open_url: handle_click(app, modifiers, col, row, regions, pending),
            },
        },
        MouseEventKind::ScrollDown => {
            selection.clear();
            app.scroll_detail(3);
            MouseOutcome::default()
        }
        MouseEventKind::ScrollUp => {
            selection.clear();
            app.scroll_detail(-3);
            MouseOutcome::default()
        }
        _ => MouseOutcome::default(),
    }
}

fn handle_click(
    app: &mut AppState,
    modifiers: KeyModifiers,
    col: u16,
    row: u16,
    regions: &[HitRegion],
    pending: &mut Option<PendingAction>,
) -> Option<String> {
    // Check in reverse order so more-specific regions (like inline [Resolve] button) win over row selection.
    for region in regions.iter().rev() {
        if col >= region.rect.x
            && col < region.rect.x.saturating_add(region.rect.width)
            && row >= region.rect.y
            && row < region.rect.y.saturating_add(region.rect.height)
        {
            match &region.action {
                HitAction::SelectRow(idx) => {
                    if app.selected_row != Some(*idx) {
                        app.detail_scroll = 0;
                        app.confirm_post = None;
                    }
                    app.selected_row = Some(*idx);
                    app.clamp_focus();
                }
                HitAction::ToggleRowResolve(idx) => {
                    if app.selected_row != Some(*idx) {
                        app.detail_scroll = 0;
                        app.confirm_post = None;
                    }
                    app.selected_row = Some(*idx);
                    app.clamp_focus();
                    *pending = Some(PendingAction::ToggleResolve);
                }
                HitAction::OpenSnippetLine(line) => {
                    app.focus = FocusTarget::Snippet;
                    *pending = Some(PendingAction::OpenCode {
                        checkout: false,
                        line_override: Some(*line),
                    });
                }
                HitAction::OpenPr(link) => {
                    app.status = match open_url_in_browser(&link.url) {
                        Ok(()) => format!("Opened PR #{} in browser.", link.number),
                        Err(error) => format!("Cannot open PR #{}: {error:#}", link.number),
                    };
                }
                HitAction::OpenUrl(url) => {
                    if modifiers.intersects(KeyModifiers::SUPER | KeyModifiers::CONTROL) {
                        return Some(url.clone());
                    }
                }
                HitAction::Trigger(PendingAction::PostThread) => {
                    *pending = app.request_post_selected();
                }
                HitAction::Trigger(action) => {
                    app.confirm_post = None;
                    *pending = Some(*action);
                }
            }
            return None;
        }
    }
    None
}

fn resolve_comment_index(
    comments: &[Comment],
    comment_index: usize,
    expected: &Comment,
) -> Result<usize> {
    if comments.get(comment_index) == Some(expected) {
        return Ok(comment_index);
    }
    comments
        .iter()
        .position(|c| c == expected)
        .context("Staged comment no longer exists; refresh and try again")
}

fn execute_action(
    client: &Client,
    feedback_dir: &Path,
    app: &mut AppState,
    explicit_pr: Option<&str>,
    revset: Option<&str>,
    action: PendingAction,
    edit_fn: &mut impl FnMut(&Store, &str, &str) -> Result<String>,
) -> Result<String> {
    match action {
        PendingAction::Refresh => {
            let review_ctx = app.review_context().cloned();
            let refreshed = if let Some(ref ctx) = review_ctx {
                let (reviews, threads) = client.fetch_review_feedback(
                    ctx.pr.number,
                    &ctx.pr.head_ref,
                    &ctx.pr.head_sha,
                )?;
                FeedbackIndex {
                    version: feedback::INDEX_VERSION,
                    host: ctx.pr.host.clone(),
                    repo: ctx.pr.repo.clone(),
                    groups: vec![feedback::IndexedGroup {
                        bookmark: ctx.pr.head_ref.clone(),
                        change_id: String::new(),
                        commit_id: String::new(),
                        pr_number: ctx.pr.number,
                        pr_title: ctx.pr.title.clone(),
                        pr_url: ctx.pr.url.clone(),
                        head_sha: ctx.pr.head_sha.clone(),
                        reviews,
                        threads,
                    }],
                }
            } else {
                feedback::fetch_stack_feedback(client, explicit_pr, revset)?
            };
            feedback::save_index(feedback_dir, &refreshed)?;
            app.index = refreshed;
            app.drafts = load_nested_draft_map(feedback_dir);
            if let Some(ctx) = review_ctx {
                app.set_review_comments(
                    load_review_comments(&ctx.draft_dir, &ctx.pr).unwrap_or_default(),
                );
            }
            app.invalidate_detail_caches();
            app.rebuild_rows(None);
            Ok("Refreshed from GitHub.".into())
        }
        PendingAction::OpenCode {
            checkout,
            line_override,
        } => match app.selected().cloned() {
            Some(SelectedItem::Thread(item)) => {
                let line = line_override.or_else(|| item.thread.effective_line());
                let change_id = (!item.change_id.is_empty()).then_some(item.change_id.as_str());
                let warn = feedback::open_in_zed(
                    &client.root,
                    change_id,
                    &item.thread.path,
                    line,
                    checkout,
                )?;
                if checkout {
                    app.invalidate_detail_caches();
                }
                let loc = format_location(&item.thread.path, line);
                Ok(match warn {
                    Some(w) => format!("Opened {loc} in Zed. {w}"),
                    None => format!("Opened {loc} in Zed."),
                })
            }
            Some(SelectedItem::ReviewComment { comment, .. }) => {
                let line = line_override.or(Some(comment.line));
                let _ = feedback::open_in_zed(&client.root, None, &comment.path, line, false)?;
                Ok(format!(
                    "Opened {}:{} in Zed.",
                    comment.path,
                    line.unwrap_or(comment.line)
                ))
            }
            None => Ok("Nothing selected.".into()),
        },
        PendingAction::EditOrReply => match app.selected().cloned() {
            Some(SelectedItem::Thread(item)) => {
                let store = feedback::open_thread_store(
                    feedback_dir,
                    &app.index.host,
                    &app.index.repo,
                    item.pr_number,
                    &item.thread.id,
                )?;
                let existing_draft = feedback::load_draft(&store)?;
                if let Some(ref draft) = existing_draft {
                    draft.editable()?;
                }
                let existing = existing_draft
                    .as_ref()
                    .and_then(|d| d.reply_body.as_deref());
                let existing_agent = existing_draft.as_ref().is_some_and(|d| d.reply_agent);
                let template = feedback::reply_template(&item.thread, existing);
                let edited = edit_fn(&store, &template, "reply")?;
                let cleaned = review_summary(&edited);
                if cleaned.trim().is_empty() {
                    return Ok("Blank reply: cancelled.".into());
                }
                let draft = feedback::stage_reply_in_store(
                    &store,
                    &app.index.host,
                    &app.index.repo,
                    &item.thread,
                    &cleaned,
                    existing_agent,
                )?;
                app.insert_draft(draft);
                app.clamp_focus();
                Ok(format!(
                    "Saved local reply for PR #{} ({}). Publish via Ctrl-Shift-X.",
                    item.pr_number, item.thread.path
                ))
            }
            Some(SelectedItem::ReviewComment {
                comment_index,
                comment,
            }) => {
                let Some(ctx) = app.review_context().cloned() else {
                    return Ok("Not in review mode.".into());
                };
                let store = Store::at(&ctx.draft_dir)?;
                let mut draft = store.load()?.context("Review draft missing")?;
                draft.editable()?;
                let resolved_index =
                    resolve_comment_index(&draft.comments, comment_index, &comment)?;
                let edited = edit_fn(&store, &comment.body, "comment")?;
                if edited.trim().is_empty() {
                    return Ok("Blank comment: edit cancelled.".into());
                }
                draft.comments[resolved_index].body = edited.trim().to_owned();
                store.save(&draft)?;
                app.set_review_comments(draft.comments);
                app.rebuild_rows(None);
                Ok(format!("Updated staged comment #{}.", resolved_index + 1))
            }
            None => Ok("Nothing selected.".into()),
        },
        PendingAction::ToggleResolve => match app.selected().cloned() {
            Some(SelectedItem::Thread(item)) => {
                let current = app
                    .draft_for(item.pr_number, &item.thread.id)
                    .is_some_and(|d| d.resolve);
                let next = !current;
                let updated = feedback::set_resolve(
                    feedback_dir,
                    &app.index.host,
                    &app.index.repo,
                    &item.thread,
                    next,
                )?;
                match updated {
                    Some(d) => app.insert_draft(d),
                    None => app.remove_draft(item.pr_number, &item.thread.id),
                }
                app.clamp_focus();
                Ok(if next {
                    "Marked thread for local resolve (not yet published).".into()
                } else {
                    "Cleared local resolve flag.".into()
                })
            }
            _ => Ok("Resolve applies to GitHub review threads.".into()),
        },
        PendingAction::PostThread => match app.selected().cloned() {
            Some(SelectedItem::Thread(item)) => {
                let result = feedback::publish_thread_draft(
                    client,
                    feedback_dir,
                    item.pr_number,
                    &item.thread.id,
                    revset,
                )?;
                app.remove_draft(item.pr_number, &item.thread.id);
                if let Some(group) = app
                    .index
                    .groups
                    .iter_mut()
                    .find(|g| g.pr_number == item.pr_number)
                    && let Some(slot) = group.threads.iter_mut().find(|t| t.id == item.thread.id)
                {
                    *slot = result.updated_thread;
                }
                let _ = feedback::save_index(feedback_dir, &app.index);
                app.invalidate_detail_caches();
                app.rebuild_rows(Some(&item.thread.id));
                Ok(match (result.posted_reply, result.resolved_thread) {
                    (true, true) => {
                        format!(
                            "Posted reply and resolved thread on PR #{}.",
                            item.pr_number
                        )
                    }
                    (true, false) => format!("Posted reply to PR #{} on GitHub.", item.pr_number),
                    (false, true) => {
                        format!("Resolved thread on PR #{} on GitHub.", item.pr_number)
                    }
                    (false, false) if result.already_resolved => {
                        format!(
                            "Thread on PR #{} was already resolved on GitHub.",
                            item.pr_number
                        )
                    }
                    (false, false) => "Nothing to post.".into(),
                })
            }
            _ => Ok("Post applies to GitHub review threads.".into()),
        },
        PendingAction::ClearOrRemove => match app.selected().cloned() {
            Some(SelectedItem::Thread(item)) => {
                let cleared = feedback::clear_staged(
                    feedback_dir,
                    &app.index.host,
                    &app.index.repo,
                    &item.thread,
                )?;
                app.remove_draft(item.pr_number, &item.thread.id);
                app.clamp_focus();
                Ok(if cleared {
                    "Cleared staged reply and resolve flag.".into()
                } else {
                    "No staged changes on this thread.".into()
                })
            }
            Some(SelectedItem::ReviewComment {
                comment_index,
                comment,
            }) => {
                let Some(ctx) = app.review_context().cloned() else {
                    return Ok("Not in review mode.".into());
                };
                let store = Store::at(&ctx.draft_dir)?;
                let mut draft = store.load()?.context("Review draft missing")?;
                draft.editable()?;
                let resolved_index =
                    resolve_comment_index(&draft.comments, comment_index, &comment)?;
                draft.comments.remove(resolved_index);
                store.save(&draft)?;
                app.set_review_comments(draft.comments);
                app.rebuild_rows(None);
                Ok(format!("Removed staged comment #{}.", resolved_index + 1))
            }
            None => Ok("Nothing selected.".into()),
        },
    }
}

pub fn print_plain_summary(index: &FeedbackIndex, feedback_dir: &Path, include_all: bool) {
    let drafts = load_nested_draft_map(feedback_dir);
    let visible = feedback::visible_threads(index, include_all);
    if visible.is_empty() {
        println!("No unresolved review threads found.");
        return;
    }
    let mut current_group: Option<usize> = None;
    for item in visible {
        if current_group != Some(item.group_index) {
            current_group = Some(item.group_index);
            if current_group != Some(0) {
                println!();
            }
            println!(
                "{} — PR #{} {} ({})",
                item.bookmark,
                item.pr_number,
                plain_status(&item.pr_title),
                item.pr_url
            );
        }
        let loc = format_location(&item.thread.path, item.thread.effective_line());
        let author = item
            .thread
            .comments
            .first()
            .map(|c| c.author.as_str())
            .unwrap_or("unknown");
        let preview = item
            .thread
            .comments
            .last()
            .map(|c| compact_preview(&c.body, 72))
            .unwrap_or_default();
        let mut tags = Vec::new();
        if item.thread.is_outdated {
            tags.push("[outdated]");
        }
        if item.thread.is_resolved {
            tags.push("[resolved]");
        }
        if let Some(draft) = drafts
            .get(&item.pr_number)
            .and_then(|by_thread| by_thread.get(&item.thread.id))
        {
            if draft.has_reply() {
                if draft.reply_agent {
                    tags.push("[agent reply staged]");
                } else {
                    tags.push("[reply staged]");
                }
            }
            if draft.resolve {
                tags.push("[resolve staged]");
            }
            if draft.attempt.is_some() {
                tags.push("[recover needed]");
            }
        }
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!(" {}", tags.join(" "))
        };
        println!("  [{}] {loc} (@{author}){tag_str} — {preview}", item.index);
    }
}
