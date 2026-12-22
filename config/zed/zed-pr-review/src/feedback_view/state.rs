use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;

use anyhow::Result;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::feedback::{self, FeedbackDraft, FeedbackIndex, IndexedGroup, IndexedThread};
use crate::github::Client;
use crate::markdown::LinkRange;
use crate::model::{Comment, PrLink, PullRequest, ThreadComment};
use crate::store::Draft;
use crate::tui::plain_status;

use super::ReviewContext;
use super::render::{
    load_code_snippet, render_review_comment_body_lines, render_thread_body_lines,
};

#[derive(Clone, Debug)]
pub(super) enum ViewMode {
    OwnStack,
    Review {
        ctx: Box<ReviewContext>,
        comments: Vec<Comment>,
    },
}

impl ViewMode {
    pub(super) fn from_review(ctx: Option<ReviewContext>, comments: Vec<Comment>) -> Self {
        match ctx {
            Some(ctx) => Self::Review {
                ctx: Box::new(ctx),
                comments,
            },
            None => Self::OwnStack,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum ListItem {
    Header(String),
    Item(SelectedItem),
}

#[derive(Clone, Debug)]
pub(super) enum SelectedItem {
    ReviewComment {
        comment_index: usize,
        comment: Comment,
    },
    Thread(Box<IndexedThread>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusTarget {
    Snippet,
    PrimaryEdit, // Reply (for thread) or Edit (for review comment)
    Resolve,     // Resolve/Unresolve (for thread)
    Post,        // Post staged reply/resolve for this thread to GitHub
    RemoveOrClear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PendingAction {
    OpenCode {
        checkout: bool,
        line_override: Option<u32>,
    },
    EditOrReply,
    ToggleResolve,
    PostThread,
    ClearOrRemove,
    Refresh,
}

#[derive(Clone, Debug)]
pub(super) struct HitRegion {
    pub(super) rect: Rect,
    pub(super) action: HitAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HitAction {
    SelectRow(usize),
    ToggleRowResolve(usize),
    OpenSnippetLine(u32),
    OpenPr(PrLink),
    OpenUrl(String),
    Trigger(PendingAction),
}

pub(super) type DraftMap = HashMap<u64, HashMap<String, FeedbackDraft>>;

pub(super) struct SnippetLine {
    pub(super) line_no: u32,
    pub(super) highlighted: bool,
    pub(super) spans: Vec<Span<'static>>,
}

pub(super) struct SnippetCache {
    pub(super) path: String,
    pub(super) start_line: Option<u32>,
    pub(super) end_line: Option<u32>,
    pub(super) head_sha: Option<String>,
    pub(super) lines: Vec<SnippetLine>,
}

impl SnippetCache {
    pub(super) fn matches(
        &self,
        path: &str,
        start_line: Option<u32>,
        end_line: Option<u32>,
        head_sha: Option<&str>,
    ) -> bool {
        self.path == path
            && self.start_line == start_line
            && self.end_line == end_line
            && self.head_sha.as_deref() == head_sha
    }
}

pub(super) enum DetailBodyKey {
    Thread {
        pr_number: u64,
        thread_id: String,
        path: String,
        comments_hash: u64,
        reply_body: Option<String>,
        reply_agent: bool,
        resolve: bool,
    },
    ReviewComment {
        comment_index: usize,
        comment: Comment,
    },
}

pub(super) struct DetailBodyCache {
    pub(super) key: DetailBodyKey,
    pub(super) lines: Vec<Line<'static>>,
    pub(super) links: Vec<LinkRange>,
}

impl DetailBodyCache {
    pub(super) fn matches_thread(
        &self,
        item: &IndexedThread,
        comments_hash: u64,
        draft: Option<&FeedbackDraft>,
    ) -> bool {
        let reply_body = draft.and_then(|d| d.reply_body.as_deref());
        let reply_agent = draft.is_some_and(|d| d.reply_agent);
        let resolve = draft.is_some_and(|d| d.resolve);
        matches!(
            &self.key,
            DetailBodyKey::Thread {
                pr_number,
                thread_id,
                path,
                comments_hash: cached_hash,
                reply_body: cached_reply,
                reply_agent: cached_agent,
                resolve: cached_resolve,
            } if *pr_number == item.pr_number
                && thread_id == &item.thread.id
                && path == &item.thread.path
                && *cached_hash == comments_hash
                && cached_reply.as_deref() == reply_body
                && *cached_agent == reply_agent
                && *cached_resolve == resolve
        )
    }

    pub(super) fn matches_review_comment(&self, comment_index: usize, comment: &Comment) -> bool {
        matches!(
            &self.key,
            DetailBodyKey::ReviewComment {
                comment_index: cached_idx,
                comment: cached_comment,
            } if *cached_idx == comment_index && cached_comment == comment
        )
    }
}

fn hash_thread_comments(comments: &[ThreadComment]) -> u64 {
    let mut hasher = DefaultHasher::new();
    comments.len().hash(&mut hasher);
    for c in comments {
        c.id.hash(&mut hasher);
        c.author.hash(&mut hasher);
        c.created_at.hash(&mut hasher);
        c.body.hash(&mut hasher);
    }
    hasher.finish()
}

pub(super) fn load_nested_draft_map(feedback_dir: &Path) -> DraftMap {
    let mut map: DraftMap = HashMap::new();
    if let Ok(drafts) = feedback::list_all_drafts(feedback_dir) {
        for (_, draft) in drafts {
            map.entry(draft.pr_number)
                .or_default()
                .insert(draft.thread_id.clone(), draft);
        }
    }
    map
}

pub(super) fn load_review_comments(draft_dir: &Path, pr: &PullRequest) -> Result<Vec<Comment>> {
    let path = draft_dir.join("draft.json");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(&path)?;
    let draft: Draft = serde_json::from_slice(&bytes)?;
    if !draft.pr.same_revision(pr) {
        return Ok(Vec::new());
    }
    Ok(draft.pending_comments().to_vec())
}

pub(super) fn short_change_id(change_id: &str) -> &str {
    match change_id.char_indices().nth(8) {
        Some((idx, _)) => &change_id[..idx],
        None => change_id,
    }
}

pub(super) struct AppState {
    pub(super) rows: Vec<ListItem>,
    pub(super) selected_row: Option<usize>,
    pub(super) list_scroll: usize,
    pub(super) detail_scroll: u16,
    pub(super) detail_max_scroll: u16,
    pub(super) focus: FocusTarget,
    pub(super) include_all: bool,
    pub(super) show_whole_stack: bool,
    pub(super) current_change_id: Option<String>,
    pub(super) confirm_post: Option<(u64, String)>,
    pub(super) status: String,
    pub(super) index: FeedbackIndex,
    pub(super) drafts: DraftMap,
    pub(super) mode: ViewMode,
    pub(super) snippet_cache: Option<SnippetCache>,
    pub(super) body_cache: Option<DetailBodyCache>,
}

impl AppState {
    pub(super) fn new(
        index: FeedbackIndex,
        drafts: DraftMap,
        mode: ViewMode,
        current_change_id: Option<String>,
        include_all: bool,
    ) -> Self {
        let mut state = Self {
            rows: Vec::new(),
            selected_row: None,
            list_scroll: 0,
            detail_scroll: 0,
            detail_max_scroll: u16::MAX,
            focus: FocusTarget::Snippet,
            include_all,
            show_whole_stack: false,
            current_change_id,
            confirm_post: None,
            status:
                "j/k: navigate · Tab/h/l: focus · Space: trigger · click snippet/buttons · q: quit"
                    .into(),
            index,
            drafts,
            mode,
            snippet_cache: None,
            body_cache: None,
        };
        state.rebuild_rows(None);
        state
    }

    pub(super) fn review_context(&self) -> Option<&ReviewContext> {
        match &self.mode {
            ViewMode::Review { ctx, .. } => Some(ctx),
            ViewMode::OwnStack => None,
        }
    }

    pub(super) fn review_pr(&self) -> Option<&PullRequest> {
        self.review_context().map(|ctx| &ctx.pr)
    }

    pub(super) fn review_comments(&self) -> &[Comment] {
        match &self.mode {
            ViewMode::Review { comments, .. } => comments,
            ViewMode::OwnStack => &[],
        }
    }

    pub(super) fn is_review_mode(&self) -> bool {
        matches!(self.mode, ViewMode::Review { .. })
    }

    pub(super) fn set_review_comments(&mut self, next: Vec<Comment>) {
        if let ViewMode::Review { comments, .. } = &mut self.mode {
            *comments = next;
        }
    }

    pub(super) fn draft_for(&self, pr_number: u64, thread_id: &str) -> Option<&FeedbackDraft> {
        self.drafts.get(&pr_number)?.get(thread_id)
    }

    pub(super) fn insert_draft(&mut self, draft: FeedbackDraft) {
        self.drafts
            .entry(draft.pr_number)
            .or_default()
            .insert(draft.thread_id.clone(), draft);
    }

    pub(super) fn remove_draft(&mut self, pr_number: u64, thread_id: &str) {
        if let Some(by_thread) = self.drafts.get_mut(&pr_number) {
            by_thread.remove(thread_id);
            if by_thread.is_empty() {
                self.drafts.remove(&pr_number);
            }
        }
    }

    pub(super) fn all_drafts(&self) -> impl Iterator<Item = &FeedbackDraft> {
        self.drafts
            .values()
            .flat_map(|by_thread| by_thread.values())
    }

    pub(super) fn invalidate_detail_caches(&mut self) {
        self.snippet_cache = None;
        self.body_cache = None;
    }

    pub(super) fn ensure_detail_cache(&mut self, client: &Client) {
        let Some(selected) = self.selected_row.and_then(|i| match self.rows.get(i) {
            Some(ListItem::Item(item)) => Some(item),
            _ => None,
        }) else {
            return;
        };

        let review_head_sha = self.review_pr().map(|p| p.head_sha.as_str());
        let (path, start_line, end_line, head_sha) = match selected {
            SelectedItem::Thread(item) => {
                let line = item.thread.effective_line();
                let start = item.thread.start_line.or(line);
                (
                    item.thread.path.as_str(),
                    start,
                    line,
                    Some(item.head_sha.as_str()),
                )
            }
            SelectedItem::ReviewComment { comment, .. } => (
                comment.path.as_str(),
                Some(comment.start_line),
                Some(comment.line),
                review_head_sha,
            ),
        };

        let snippet_hit = self
            .snippet_cache
            .as_ref()
            .is_some_and(|c| c.matches(path, start_line, end_line, head_sha));
        if !snippet_hit {
            let lines = load_code_snippet(client, path, start_line, end_line, head_sha);
            self.snippet_cache = Some(SnippetCache {
                path: path.to_owned(),
                start_line,
                end_line,
                head_sha: head_sha.map(str::to_owned),
                lines,
            });
        }

        match selected {
            SelectedItem::Thread(item) => {
                let draft = self
                    .drafts
                    .get(&item.pr_number)
                    .and_then(|m| m.get(&item.thread.id));
                let comments_hash = hash_thread_comments(&item.thread.comments);
                let body_hit = self
                    .body_cache
                    .as_ref()
                    .is_some_and(|c| c.matches_thread(item, comments_hash, draft));
                if !body_hit {
                    let (lines, links) = render_thread_body_lines(item, draft);
                    self.body_cache = Some(DetailBodyCache {
                        key: DetailBodyKey::Thread {
                            pr_number: item.pr_number,
                            thread_id: item.thread.id.clone(),
                            path: item.thread.path.clone(),
                            comments_hash,
                            reply_body: draft.and_then(|d| d.reply_body.clone()),
                            reply_agent: draft.is_some_and(|d| d.reply_agent),
                            resolve: draft.is_some_and(|d| d.resolve),
                        },
                        lines,
                        links,
                    });
                }
            }
            SelectedItem::ReviewComment {
                comment_index,
                comment,
            } => {
                let body_hit = self
                    .body_cache
                    .as_ref()
                    .is_some_and(|c| c.matches_review_comment(*comment_index, comment));
                if !body_hit {
                    let (lines, links) = render_review_comment_body_lines(*comment_index, comment);
                    self.body_cache = Some(DetailBodyCache {
                        key: DetailBodyKey::ReviewComment {
                            comment_index: *comment_index,
                            comment: comment.clone(),
                        },
                        lines,
                        links,
                    });
                }
            }
        }
    }

    pub(super) fn active_group(&self) -> Option<&IndexedGroup> {
        if self.is_review_mode() {
            return self.index.groups.first();
        }
        let cid = self.current_change_id.as_deref()?;
        self.index.groups.iter().find(|g| g.change_id == cid)
    }

    pub(super) fn set_current_revision(
        &mut self,
        change_id: Option<String>,
        index: FeedbackIndex,
        mode: ViewMode,
        drafts: DraftMap,
    ) {
        self.current_change_id = change_id;
        self.index = index;
        self.mode = mode;
        self.drafts = drafts;
        self.list_scroll = 0;
        self.selected_row = None;
        self.confirm_post = None;
        self.detail_scroll = 0;
        self.detail_max_scroll = u16::MAX;
        self.focus = FocusTarget::Snippet;
        self.invalidate_detail_caches();
        self.rebuild_rows(None);
    }

    pub(super) fn sync_drafts(
        &mut self,
        drafts: Option<DraftMap>,
        review_comments: Option<Vec<Comment>>,
    ) -> bool {
        let drafts_changed = drafts.as_ref().is_some_and(|d| *d != self.drafts);
        let comments_changed = match (&self.mode, &review_comments) {
            (ViewMode::Review { comments, .. }, Some(next)) => next != comments,
            _ => false,
        };
        if !drafts_changed && !comments_changed {
            return false;
        }
        let keep_thread = match self.selected() {
            Some(SelectedItem::Thread(t)) => Some(t.thread.id.clone()),
            _ => None,
        };
        if let Some(drafts) = drafts {
            self.drafts = drafts;
        }
        if let (ViewMode::Review { comments, .. }, Some(next)) = (&mut self.mode, review_comments) {
            *comments = next;
        }
        if comments_changed {
            self.rebuild_rows(keep_thread.as_deref());
        } else {
            self.clamp_focus();
        }
        true
    }

    pub(super) fn rebuild_rows(&mut self, preserve_thread_id: Option<&str>) {
        let mut rows = Vec::new();
        if let ViewMode::Review { ctx, comments } = &self.mode {
            rows.push(ListItem::Header(format!(
                "Your Staged Comments — PR #{} ({})",
                ctx.pr.number,
                comments.len()
            )));
            for (idx, comment) in comments.iter().enumerate() {
                rows.push(ListItem::Item(SelectedItem::ReviewComment {
                    comment_index: idx,
                    comment: comment.clone(),
                }));
            }
        }

        let is_review = self.is_review_mode();
        let filter_change_id = if !is_review && !self.show_whole_stack {
            self.current_change_id.as_deref()
        } else {
            None
        };

        let visible = feedback::visible_threads(&self.index, self.include_all);
        let mut current_group: Option<usize> = None;
        for item in visible {
            if let Some(cid) = filter_change_id
                && item.change_id != cid
            {
                continue;
            }
            if current_group != Some(item.group_index) {
                current_group = Some(item.group_index);
                let title = if is_review {
                    format!("Existing PR #{} Review Threads", item.pr_number)
                } else {
                    format!(
                        "{} — PR #{} {}",
                        item.bookmark,
                        item.pr_number,
                        plain_status(&item.pr_title)
                    )
                };
                rows.push(ListItem::Header(title));
            }
            rows.push(ListItem::Item(SelectedItem::Thread(Box::new(item))));
        }

        self.rows = rows;
        let next_sel = if let Some(tid) = preserve_thread_id {
            self.rows.iter().position(
                |r| matches!(r, ListItem::Item(SelectedItem::Thread(t)) if t.thread.id == tid),
            )
        } else {
            None
        };
        self.selected_row = next_sel.or_else(|| {
            self.selected_row
                .filter(|&i| i < self.rows.len() && matches!(self.rows[i], ListItem::Item(_)))
                .or_else(|| {
                    self.rows
                        .iter()
                        .position(|r| matches!(r, ListItem::Item(_)))
                })
        });
        self.clamp_focus();
    }

    pub(super) fn selected(&self) -> Option<&SelectedItem> {
        match self.selected_row.and_then(|i| self.rows.get(i)) {
            Some(ListItem::Item(item)) => Some(item),
            _ => None,
        }
    }

    pub(super) fn available_focus_targets(&self) -> Vec<FocusTarget> {
        match self.selected() {
            Some(SelectedItem::ReviewComment { .. }) => vec![
                FocusTarget::Snippet,
                FocusTarget::PrimaryEdit,
                FocusTarget::RemoveOrClear,
            ],
            Some(SelectedItem::Thread(item)) => {
                let mut targets = vec![
                    FocusTarget::Snippet,
                    FocusTarget::PrimaryEdit,
                    FocusTarget::Resolve,
                ];
                if self
                    .draft_for(item.pr_number, &item.thread.id)
                    .is_some_and(FeedbackDraft::has_staged_work)
                {
                    targets.push(FocusTarget::Post);
                    targets.push(FocusTarget::RemoveOrClear);
                }
                targets
            }
            None => vec![FocusTarget::Snippet],
        }
    }

    pub(super) fn clamp_focus(&mut self) {
        let targets = self.available_focus_targets();
        if !targets.contains(&self.focus) {
            self.focus = targets[0];
        }
    }

    pub(super) fn move_selection(&mut self, delta: isize) {
        let selectable: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| matches!(r, ListItem::Item(_)).then_some(i))
            .collect();
        if selectable.is_empty() {
            self.selected_row = None;
            return;
        }
        let current_pos = self
            .selected_row
            .and_then(|sel| selectable.iter().position(|&i| i == sel))
            .unwrap_or(0);
        let next_pos = if delta >= 0 {
            (current_pos + delta as usize).min(selectable.len() - 1)
        } else {
            current_pos.saturating_sub(delta.unsigned_abs())
        };
        self.selected_row = Some(selectable[next_pos]);
        self.confirm_post = None;
        self.detail_scroll = 0;
        self.detail_max_scroll = u16::MAX;
        self.clamp_focus();
    }

    pub(super) fn request_post_selected(&mut self) -> Option<PendingAction> {
        let Some(SelectedItem::Thread(item)) = self.selected().cloned() else {
            self.confirm_post = None;
            self.status = "Post applies to GitHub review threads.".into();
            return None;
        };
        let Some(draft) = self.draft_for(item.pr_number, &item.thread.id) else {
            self.confirm_post = None;
            self.status = "No staged reply or resolve on this thread.".into();
            return None;
        };
        if !draft.has_staged_work() {
            self.confirm_post = None;
            self.status = "No staged reply or resolve on this thread.".into();
            return None;
        }
        let target = (item.pr_number, item.thread.id.clone());
        if self.confirm_post.as_ref() == Some(&target) {
            self.confirm_post = None;
            return Some(PendingAction::PostThread);
        }
        let what = match (draft.has_reply(), draft.resolve) {
            (true, true) => "staged reply + resolve",
            (true, false) => "staged reply",
            (false, true) => "staged resolve",
            (false, false) => unreachable!(),
        };
        self.status = format!(
            "Post {what} to PR #{} on GitHub? Press y (or click [Confirm Post]) to confirm, any other key to cancel.",
            item.pr_number
        );
        self.confirm_post = Some(target);
        None
    }

    pub(super) fn scroll_detail(&mut self, delta: i16) {
        if delta >= 0 {
            self.detail_scroll = self
                .detail_scroll
                .saturating_add(delta as u16)
                .min(self.detail_max_scroll);
        } else {
            self.detail_scroll = self.detail_scroll.saturating_sub(delta.unsigned_abs());
        }
    }

    pub(super) fn cycle_focus(&mut self, backward: bool) {
        let targets = self.available_focus_targets();
        if targets.is_empty() {
            return;
        }
        let pos = targets.iter().position(|&t| t == self.focus).unwrap_or(0);
        let next = if backward {
            (pos + targets.len() - 1) % targets.len()
        } else {
            (pos + 1) % targets.len()
        };
        self.focus = targets[next];
    }

    pub(super) fn focus_action(&self) -> Option<PendingAction> {
        self.selected()?;
        match self.focus {
            FocusTarget::Snippet => Some(PendingAction::OpenCode {
                checkout: false,
                line_override: None,
            }),
            FocusTarget::PrimaryEdit => Some(PendingAction::EditOrReply),
            FocusTarget::Resolve => Some(PendingAction::ToggleResolve),
            FocusTarget::Post => Some(PendingAction::PostThread),
            FocusTarget::RemoveOrClear => Some(PendingAction::ClearOrRemove),
        }
    }
}
