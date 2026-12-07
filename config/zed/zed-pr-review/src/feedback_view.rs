//! Interactive TUI (`ctrl-shift-f`) for viewing and acting on PR feedback.
//!
//! Dual-purpose:
//! - On your own stack: shows GitHub review threads grouped by revision/bookmark
//!   with local reply drafting and local resolve toggling.
//! - On a `review/pr-*` review stack: shows your staged inline review comments
//!   alongside existing GitHub review threads on that PR.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::ffi::OsString;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use crate::feedback::{self, FeedbackDraft, FeedbackIndex, IndexedGroup, IndexedThread};
use crate::github::Client;
use crate::highlight::highlight_code_line;
use crate::log_data::is_valid_pr_url;
use crate::log_view::open_url_in_browser;
use crate::markdown::render_markdown;
use crate::message::review_summary;
use crate::model::{Comment, PrLink, PullRequest, ThreadComment};
use crate::push;
use crate::review_stack;
use crate::store::{Draft, Store};
use crate::tui::{Screen, plain_status};

const SNIPPET_CONTEXT: usize = 4;
const WATCH_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Debug)]
pub struct ReviewContext {
    pub pr: PullRequest,
    pub draft_dir: PathBuf,
}

#[derive(Clone, Debug)]
enum ListRow {
    Header(String),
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
    RemoveOrClear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingAction {
    OpenCode {
        checkout: bool,
        line_override: Option<u32>,
    },
    EditOrReply,
    ToggleResolve,
    ClearOrRemove,
    Refresh,
}

#[derive(Clone, Debug)]
struct HitRegion {
    rect: Rect,
    action: HitAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HitAction {
    SelectRow(usize),
    ToggleRowResolve(usize),
    OpenSnippetLine(u32),
    OpenPr(PrLink),
    Trigger(PendingAction),
}

type DraftMap = HashMap<u64, HashMap<String, FeedbackDraft>>;

struct SnippetLine {
    line_no: u32,
    highlighted: bool,
    spans: Vec<Span<'static>>,
}

struct SnippetCache {
    path: String,
    start_line: Option<u32>,
    end_line: Option<u32>,
    head_sha: Option<String>,
    lines: Vec<SnippetLine>,
}

impl SnippetCache {
    fn matches(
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

enum DetailBodyKey {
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

struct DetailBodyCache {
    key: DetailBodyKey,
    lines: Vec<Line<'static>>,
}

impl DetailBodyCache {
    fn matches_thread(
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

    fn matches_review_comment(&self, comment_index: usize, comment: &Comment) -> bool {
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

fn load_nested_draft_map(feedback_dir: &Path) -> DraftMap {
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct FeedbackDirFingerprint {
    dir_mtime: Option<SystemTime>,
    entries: Vec<(OsString, Option<SystemTime>, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReviewDraftFingerprint {
    draft_dir: PathBuf,
    file: Option<(Option<SystemTime>, u64)>,
}

fn file_fingerprint(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

fn feedback_dir_fingerprint(feedback_dir: &Path) -> FeedbackDirFingerprint {
    let dir_mtime = fs::metadata(feedback_dir)
        .ok()
        .and_then(|m| m.modified().ok());
    let Ok(read_dir) = fs::read_dir(feedback_dir) else {
        return FeedbackDirFingerprint {
            dir_mtime,
            entries: Vec::new(),
        };
    };
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let draft_path = entry.path().join("draft.json");
        if let Some((mtime, len)) = file_fingerprint(&draft_path) {
            entries.push((entry.file_name(), mtime, len));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    FeedbackDirFingerprint { dir_mtime, entries }
}

struct AppState {
    rows: Vec<ListRow>,
    selected_row: Option<usize>,
    list_scroll: usize,
    detail_scroll: u16,
    focus: FocusTarget,
    include_all: bool,
    show_whole_stack: bool,
    current_change_id: Option<String>,
    status: String,
    index: FeedbackIndex,
    drafts: DraftMap,
    review_comments: Vec<Comment>,
    review_pr: Option<PullRequest>,
    snippet_cache: Option<SnippetCache>,
    body_cache: Option<DetailBodyCache>,
}

impl AppState {
    fn new(
        index: FeedbackIndex,
        drafts: DraftMap,
        review_pr: Option<PullRequest>,
        review_comments: Vec<Comment>,
        current_change_id: Option<String>,
        include_all: bool,
    ) -> Self {
        let mut state = Self {
            rows: Vec::new(),
            selected_row: None,
            list_scroll: 0,
            detail_scroll: 0,
            focus: FocusTarget::Snippet,
            include_all,
            show_whole_stack: false,
            current_change_id,
            status:
                "j/k: navigate · Tab/h/l: focus · Space: trigger · click snippet/buttons · q: quit"
                    .into(),
            index,
            drafts,
            review_comments,
            review_pr,
            snippet_cache: None,
            body_cache: None,
        };
        state.rebuild_rows(None);
        state
    }

    fn draft_for(&self, pr_number: u64, thread_id: &str) -> Option<&FeedbackDraft> {
        self.drafts.get(&pr_number)?.get(thread_id)
    }

    fn insert_draft(&mut self, draft: FeedbackDraft) {
        self.drafts
            .entry(draft.pr_number)
            .or_default()
            .insert(draft.thread_id.clone(), draft);
    }

    fn remove_draft(&mut self, pr_number: u64, thread_id: &str) {
        if let Some(by_thread) = self.drafts.get_mut(&pr_number) {
            by_thread.remove(thread_id);
            if by_thread.is_empty() {
                self.drafts.remove(&pr_number);
            }
        }
    }

    fn all_drafts(&self) -> impl Iterator<Item = &FeedbackDraft> {
        self.drafts
            .values()
            .flat_map(|by_thread| by_thread.values())
    }

    fn invalidate_detail_caches(&mut self) {
        self.snippet_cache = None;
        self.body_cache = None;
    }

    fn ensure_detail_cache(&mut self, client: &Client) {
        let Some(selected) = self.selected_row.and_then(|i| self.rows.get(i)) else {
            return;
        };

        let (path, start_line, end_line, head_sha) = match selected {
            ListRow::Thread(item) => {
                let line = item.thread.effective_line();
                let start = item.thread.start_line.or(line);
                (
                    item.thread.path.as_str(),
                    start,
                    line,
                    Some(item.head_sha.as_str()),
                )
            }
            ListRow::ReviewComment { comment, .. } => (
                comment.path.as_str(),
                Some(comment.start_line),
                Some(comment.line),
                self.review_pr.as_ref().map(|p| p.head_sha.as_str()),
            ),
            ListRow::Header(_) => return,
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
            ListRow::Thread(item) => {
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
                    let lines = render_thread_body_lines(item, draft);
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
                    });
                }
            }
            ListRow::ReviewComment {
                comment_index,
                comment,
            } => {
                let body_hit = self
                    .body_cache
                    .as_ref()
                    .is_some_and(|c| c.matches_review_comment(*comment_index, comment));
                if !body_hit {
                    let lines = render_review_comment_body_lines(*comment_index, comment);
                    self.body_cache = Some(DetailBodyCache {
                        key: DetailBodyKey::ReviewComment {
                            comment_index: *comment_index,
                            comment: comment.clone(),
                        },
                        lines,
                    });
                }
            }
            ListRow::Header(_) => {}
        }
    }

    fn active_group(&self) -> Option<&IndexedGroup> {
        if self.review_pr.is_some() {
            return self.index.groups.first();
        }
        let cid = self.current_change_id.as_deref()?;
        self.index.groups.iter().find(|g| g.change_id == cid)
    }

    fn set_current_revision(
        &mut self,
        change_id: Option<String>,
        index: FeedbackIndex,
        review_pr: Option<PullRequest>,
        review_comments: Vec<Comment>,
        drafts: DraftMap,
    ) {
        self.current_change_id = change_id;
        self.index = index;
        self.review_pr = review_pr;
        self.review_comments = review_comments;
        self.drafts = drafts;
        self.list_scroll = 0;
        self.selected_row = None;
        self.focus = FocusTarget::Snippet;
        self.invalidate_detail_caches();
        self.rebuild_rows(None);
    }

    fn sync_drafts(
        &mut self,
        drafts: Option<DraftMap>,
        review_comments: Option<Vec<Comment>>,
    ) -> bool {
        let drafts_changed = drafts.as_ref().is_some_and(|d| *d != self.drafts);
        let comments_changed = review_comments
            .as_ref()
            .is_some_and(|comments| *comments != self.review_comments);
        if !drafts_changed && !comments_changed {
            return false;
        }
        let keep_thread = match self.selected() {
            Some(ListRow::Thread(t)) => Some(t.thread.id.clone()),
            _ => None,
        };
        if let Some(drafts) = drafts {
            self.drafts = drafts;
        }
        if let Some(comments) = review_comments {
            self.review_comments = comments;
        }
        if comments_changed {
            self.rebuild_rows(keep_thread.as_deref());
        } else {
            self.clamp_focus();
        }
        true
    }

    fn rebuild_rows(&mut self, preserve_thread_id: Option<&str>) {
        let mut rows = Vec::new();
        if let Some(ref pr) = self.review_pr {
            rows.push(ListRow::Header(format!(
                "Your Staged Comments — PR #{} ({})",
                pr.number,
                self.review_comments.len()
            )));
            for (idx, comment) in self.review_comments.iter().enumerate() {
                rows.push(ListRow::ReviewComment {
                    comment_index: idx,
                    comment: comment.clone(),
                });
            }
        }

        let filter_change_id = if self.review_pr.is_none() && !self.show_whole_stack {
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
                let title = if self.review_pr.is_some() {
                    format!("Existing PR #{} Review Threads", item.pr_number)
                } else {
                    format!(
                        "{} — PR #{} {}",
                        item.bookmark,
                        item.pr_number,
                        plain_status(&item.pr_title)
                    )
                };
                rows.push(ListRow::Header(title));
            }
            rows.push(ListRow::Thread(Box::new(item)));
        }

        self.rows = rows;
        let next_sel = if let Some(tid) = preserve_thread_id {
            self.rows
                .iter()
                .position(|r| matches!(r, ListRow::Thread(t) if t.thread.id == tid))
        } else {
            None
        };
        self.selected_row = next_sel.or_else(|| {
            self.selected_row
                .filter(|&i| i < self.rows.len() && !matches!(self.rows[i], ListRow::Header(_)))
                .or_else(|| {
                    self.rows
                        .iter()
                        .position(|r| !matches!(r, ListRow::Header(_)))
                })
        });
        self.clamp_focus();
    }

    fn selected(&self) -> Option<&ListRow> {
        self.selected_row.and_then(|i| self.rows.get(i))
    }

    fn available_focus_targets(&self) -> Vec<FocusTarget> {
        match self.selected() {
            Some(ListRow::ReviewComment { .. }) => vec![
                FocusTarget::Snippet,
                FocusTarget::PrimaryEdit,
                FocusTarget::RemoveOrClear,
            ],
            Some(ListRow::Thread(item)) => {
                let mut targets = vec![
                    FocusTarget::Snippet,
                    FocusTarget::PrimaryEdit,
                    FocusTarget::Resolve,
                ];
                if self
                    .draft_for(item.pr_number, &item.thread.id)
                    .is_some_and(FeedbackDraft::has_staged_work)
                {
                    targets.push(FocusTarget::RemoveOrClear);
                }
                targets
            }
            _ => vec![FocusTarget::Snippet],
        }
    }

    fn clamp_focus(&mut self) {
        let targets = self.available_focus_targets();
        if !targets.contains(&self.focus) {
            self.focus = targets[0];
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let selectable: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| (!matches!(r, ListRow::Header(_))).then_some(i))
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
        self.detail_scroll = 0;
        self.clamp_focus();
    }

    fn cycle_focus(&mut self, backward: bool) {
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

    fn focus_action(&self) -> Option<PendingAction> {
        self.selected()?;
        match self.focus {
            FocusTarget::Snippet => Some(PendingAction::OpenCode {
                checkout: false,
                line_override: None,
            }),
            FocusTarget::PrimaryEdit => Some(PendingAction::EditOrReply),
            FocusTarget::Resolve => Some(PendingAction::ToggleResolve),
            FocusTarget::RemoveOrClear => Some(PendingAction::ClearOrRemove),
        }
    }
}

enum WatchRequest {
    Check { generation: u64 },
    ForceRefresh { generation: u64 },
}

enum WatchReply {
    Switching {
        generation: u64,
        change_id: String,
        client: Option<Client>,
        review_ctx: Option<ReviewContext>,
        review_comments: Vec<Comment>,
        drafts: DraftMap,
        status: String,
    },
    Switched {
        generation: u64,
        change_id: String,
        client: Option<Client>,
        index: FeedbackIndex,
        review_ctx: Option<ReviewContext>,
        review_comments: Vec<Comment>,
        drafts: DraftMap,
        status: String,
    },
    DraftsSynced {
        generation: u64,
        drafts: Option<DraftMap>,
        review_comments: Option<Vec<Comment>>,
    },
    Error {
        generation: u64,
        message: String,
    },
}

struct WatchWorkerHandle {
    requests: mpsc::Sender<WatchRequest>,
    replies: mpsc::Receiver<WatchReply>,
}

struct WatchWorkerState {
    default_client: Client,
    workspace_client: Option<Client>,
    state_dir: PathBuf,
    feedback_dir: PathBuf,
    last_change_id: Option<String>,
    review_cache: HashMap<(u64, String), IndexedGroup>,
    stack_index: Option<FeedbackIndex>,
    last_feedback_fingerprint: Option<FeedbackDirFingerprint>,
    last_review_fingerprint: Option<Option<ReviewDraftFingerprint>>,
}

impl WatchWorkerState {
    fn resolve_workspace_client(&mut self) -> Result<Client> {
        if let Some(ref client) = self.workspace_client {
            return Ok(client.clone());
        }
        let client = Client::for_workspace(&self.default_client.root, None)?;
        self.workspace_client = Some(client.clone());
        Ok(client)
    }

    fn reload_drafts_if_changed(&mut self) -> Option<DraftMap> {
        let fp = feedback_dir_fingerprint(&self.feedback_dir);
        if self.last_feedback_fingerprint.as_ref() == Some(&fp) {
            return None;
        }
        let drafts = load_nested_draft_map(&self.feedback_dir);
        self.last_feedback_fingerprint = Some(fp);
        Some(drafts)
    }

    fn load_all_drafts_and_fingerprint(&mut self) -> DraftMap {
        let fp = feedback_dir_fingerprint(&self.feedback_dir);
        let drafts = load_nested_draft_map(&self.feedback_dir);
        self.last_feedback_fingerprint = Some(fp);
        drafts
    }

    fn handle_request(&mut self, request: WatchRequest, replies: &mpsc::Sender<WatchReply>) {
        let (generation, force) = match request {
            WatchRequest::Check { generation } => (generation, false),
            WatchRequest::ForceRefresh { generation } => (generation, true),
        };

        let rev = match review_stack::current_revision_readonly(&self.default_client.root) {
            Ok(rev) => rev,
            Err(err) => {
                if force {
                    let _ = replies.send(WatchReply::Error {
                        generation,
                        message: format!("Error: {err:#}"),
                    });
                } else {
                    let drafts = self.reload_drafts_if_changed();
                    let _ = replies.send(WatchReply::DraftsSynced {
                        generation,
                        drafts,
                        review_comments: None,
                    });
                }
                return;
            }
        };

        let changed = self.last_change_id.as_deref() != Some(rev.change_id.as_str());
        if !changed && !force {
            let drafts = self.reload_drafts_if_changed();
            let review_entry =
                review_stack::review_entry_for_change(&self.state_dir, &rev.change_id);
            let review_fp = review_entry.as_ref().map(|entry| {
                let draft_dir = self.state_dir.join(&entry.draft_key);
                ReviewDraftFingerprint {
                    file: file_fingerprint(&draft_dir.join("draft.json")),
                    draft_dir,
                }
            });
            let review_comments = if self.last_review_fingerprint.as_ref() == Some(&review_fp) {
                None
            } else {
                let comments = review_entry.map(|entry| {
                    let draft_dir = self.state_dir.join(&entry.draft_key);
                    load_review_comments(&draft_dir, &entry.pr).unwrap_or_default()
                });
                self.last_review_fingerprint = Some(review_fp);
                comments
            };
            let _ = replies.send(WatchReply::DraftsSynced {
                generation,
                drafts,
                review_comments,
            });
            return;
        }

        let drafts = self.load_all_drafts_and_fingerprint();

        if let Some(entry) = review_stack::review_entry_for_change(&self.state_dir, &rev.change_id)
        {
            let pr_client = Client {
                root: self.default_client.root.clone(),
                git_dir: self.default_client.git_dir.clone(),
                host: entry.pr.host.clone(),
                repo: entry.pr.repo.clone(),
                reviewer: entry.pr.reviewer.clone(),
            };
            let ctx = ReviewContext {
                draft_dir: self.state_dir.join(&entry.draft_key),
                pr: entry.pr.clone(),
            };
            let review_fp = Some(ReviewDraftFingerprint {
                file: file_fingerprint(&ctx.draft_dir.join("draft.json")),
                draft_dir: ctx.draft_dir.clone(),
            });
            let review_comments = load_review_comments(&ctx.draft_dir, &ctx.pr).unwrap_or_default();
            self.last_review_fingerprint = Some(review_fp);
            let cache_key = (entry.pr.number, entry.pr.head_sha.clone());

            if !force && let Some(cached_group) = self.review_cache.get(&cache_key).cloned() {
                self.last_change_id = Some(rev.change_id.clone());
                let index = FeedbackIndex {
                    version: feedback::INDEX_VERSION,
                    host: entry.pr.host.clone(),
                    repo: entry.pr.repo.clone(),
                    groups: vec![cached_group],
                };
                let _ = replies.send(WatchReply::Switched {
                    generation,
                    change_id: rev.change_id,
                    client: Some(pr_client),
                    index,
                    review_ctx: Some(ctx),
                    review_comments,
                    drafts,
                    status: format!(
                        "Switched to PR #{} ({}).",
                        entry.pr.number,
                        plain_status(&entry.pr.title)
                    ),
                });
                return;
            }

            let loading_msg = if force {
                format!("Refreshing PR #{} from GitHub…", entry.pr.number)
            } else {
                format!("Loading feedback for PR #{}…", entry.pr.number)
            };
            let _ = replies.send(WatchReply::Switching {
                generation,
                change_id: rev.change_id.clone(),
                client: Some(pr_client.clone()),
                review_ctx: Some(ctx.clone()),
                review_comments: review_comments.clone(),
                drafts: drafts.clone(),
                status: loading_msg,
            });

            match pr_client.fetch_review_threads(
                entry.pr.number,
                &entry.pr.head_ref,
                &entry.pr.head_sha,
            ) {
                Ok(threads) => {
                    self.last_change_id = Some(rev.change_id.clone());
                    let group = IndexedGroup {
                        bookmark: entry.pr.head_ref.clone(),
                        change_id: entry.change_id.clone(),
                        commit_id: entry.commit_id.clone(),
                        pr_number: entry.pr.number,
                        pr_title: entry.pr.title.clone(),
                        pr_url: entry.pr.url.clone(),
                        head_sha: entry.pr.head_sha.clone(),
                        threads,
                    };
                    self.review_cache.insert(cache_key, group.clone());
                    let index = FeedbackIndex {
                        version: feedback::INDEX_VERSION,
                        host: entry.pr.host.clone(),
                        repo: entry.pr.repo.clone(),
                        groups: vec![group],
                    };
                    let status = if force {
                        format!("Refreshed PR #{} from GitHub.", entry.pr.number)
                    } else {
                        format!(
                            "Switched to PR #{} ({}).",
                            entry.pr.number,
                            plain_status(&entry.pr.title)
                        )
                    };
                    let _ = replies.send(WatchReply::Switched {
                        generation,
                        change_id: rev.change_id,
                        client: Some(pr_client),
                        index,
                        review_ctx: Some(ctx),
                        review_comments,
                        drafts,
                        status,
                    });
                }
                Err(err) => {
                    let _ = replies.send(WatchReply::Error {
                        generation,
                        message: format!("Error loading PR #{}: {err:#}", entry.pr.number),
                    });
                }
            }
            return;
        }

        // Own-stack mode.
        self.last_review_fingerprint = Some(None);
        let cached_hit = !force
            && self
                .stack_index
                .as_ref()
                .is_some_and(|idx| idx.groups.iter().any(|g| g.change_id == rev.change_id));

        if cached_hit && let Some(index) = self.stack_index.clone() {
            self.last_change_id = Some(rev.change_id.clone());
            let status = match index.groups.iter().find(|g| g.change_id == rev.change_id) {
                Some(group) => format!(
                    "Switched to PR #{} ({}).",
                    group.pr_number,
                    plain_status(&group.bookmark)
                ),
                None => format!(
                    "No open PR for current revision ({}).",
                    short_change_id(&rev.change_id)
                ),
            };
            let client = self.workspace_client.clone();
            let _ = replies.send(WatchReply::Switched {
                generation,
                change_id: rev.change_id,
                client,
                index,
                review_ctx: None,
                review_comments: Vec::new(),
                drafts,
                status,
            });
            return;
        }

        // Check locally whether @ has a bookmark in the stack before hitting GitHub.
        let needs_fetch = if force {
            true
        } else {
            push::discover_stack_bookmarks(
                &self.default_client.root,
                &self.default_client.git_dir,
                None,
                true,
            )
            .ok()
            .is_some_and(|bms| bms.iter().any(|b| b.change_id == rev.change_id))
        };

        if !needs_fetch {
            self.last_change_id = Some(rev.change_id.clone());
            let index = self.stack_index.clone().unwrap_or_else(|| FeedbackIndex {
                version: feedback::INDEX_VERSION,
                host: self.default_client.host.clone(),
                repo: self.default_client.repo.clone(),
                groups: Vec::new(),
            });
            let status = format!(
                "No open PR for current revision ({}).",
                short_change_id(&rev.change_id)
            );
            let client = self.workspace_client.clone();
            let _ = replies.send(WatchReply::Switched {
                generation,
                change_id: rev.change_id,
                client,
                index,
                review_ctx: None,
                review_comments: Vec::new(),
                drafts,
                status,
            });
            return;
        }

        let loading_msg = if force {
            "Refreshing feedback from GitHub…".into()
        } else {
            format!("Loading feedback for {}…", short_change_id(&rev.change_id))
        };
        let _ = replies.send(WatchReply::Switching {
            generation,
            change_id: rev.change_id.clone(),
            client: self.workspace_client.clone(),
            review_ctx: None,
            review_comments: Vec::new(),
            drafts: drafts.clone(),
            status: loading_msg,
        });

        let ws_client = match self.resolve_workspace_client() {
            Ok(client) => client,
            Err(err) => {
                let _ = replies.send(WatchReply::Error {
                    generation,
                    message: format!("Error: {err:#}"),
                });
                return;
            }
        };

        match feedback::fetch_stack_feedback(&ws_client, None, None) {
            Ok(index) => {
                self.last_change_id = Some(rev.change_id.clone());
                let _ = feedback::save_index(&self.feedback_dir, &index);
                self.stack_index = Some(index.clone());
                let status = if force {
                    "Refreshed from GitHub.".into()
                } else {
                    match index.groups.iter().find(|g| g.change_id == rev.change_id) {
                        Some(group) => format!(
                            "Switched to PR #{} ({}).",
                            group.pr_number,
                            plain_status(&group.bookmark)
                        ),
                        None => format!(
                            "No open PR for current revision ({}).",
                            short_change_id(&rev.change_id)
                        ),
                    }
                };
                let _ = replies.send(WatchReply::Switched {
                    generation,
                    change_id: rev.change_id,
                    client: Some(ws_client),
                    index,
                    review_ctx: None,
                    review_comments: Vec::new(),
                    drafts,
                    status,
                });
            }
            Err(err) => {
                let _ = replies.send(WatchReply::Error {
                    generation,
                    message: format!("Error: {err:#}"),
                });
            }
        }
    }
}

fn spawn_watch_worker(
    default_client: Client,
    state_dir: PathBuf,
    feedback_dir: PathBuf,
    initial_change_id: Option<String>,
    initial_index: &FeedbackIndex,
    review_ctx: Option<&ReviewContext>,
) -> Option<WatchWorkerHandle> {
    let mut review_cache = HashMap::new();
    let initial_review_fp = review_ctx.map(|ctx| ReviewDraftFingerprint {
        file: file_fingerprint(&ctx.draft_dir.join("draft.json")),
        draft_dir: ctx.draft_dir.clone(),
    });
    let (workspace_client, stack_index) = if let Some(ctx) = review_ctx {
        if let Some(group) = initial_index.groups.first() {
            review_cache.insert((ctx.pr.number, ctx.pr.head_sha.clone()), group.clone());
        }
        (None, None)
    } else {
        (Some(default_client.clone()), Some(initial_index.clone()))
    };

    let initial_fb_fp = feedback_dir_fingerprint(&feedback_dir);
    let mut worker = WatchWorkerState {
        default_client,
        workspace_client,
        state_dir,
        feedback_dir,
        last_change_id: initial_change_id,
        review_cache,
        stack_index,
        last_feedback_fingerprint: Some(initial_fb_fp),
        last_review_fingerprint: Some(initial_review_fp),
    };

    let (requests, jobs) = mpsc::channel();
    let (results, replies) = mpsc::channel();
    std::thread::Builder::new()
        .name("feedback-watch".into())
        .spawn(move || {
            while let Ok(req) = jobs.recv() {
                worker.handle_request(req, &results);
            }
        })
        .ok()?;
    Some(WatchWorkerHandle { requests, replies })
}

fn short_change_id(change_id: &str) -> &str {
    match change_id.char_indices().nth(8) {
        Some((idx, _)) => &change_id[..idx],
        None => change_id,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    client: &Client,
    state_dir: &Path,
    feedback_dir: &Path,
    initial_index: FeedbackIndex,
    mut review_ctx: Option<ReviewContext>,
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

    let (review_pr, review_comments) = match &review_ctx {
        Some(ctx) => {
            let comments = load_review_comments(&ctx.draft_dir, &ctx.pr).unwrap_or_default();
            (Some(ctx.pr.clone()), comments)
        }
        None => (None, Vec::new()),
    };
    let drafts = load_nested_draft_map(feedback_dir);
    let mut app = AppState::new(
        initial_index,
        drafts,
        review_pr,
        review_comments,
        current_change_id.clone(),
        include_all,
    );

    let mut active_client = client.clone();
    let mut watch_worker = if follow_current {
        spawn_watch_worker(
            client.clone(),
            state_dir.to_owned(),
            feedback_dir.to_owned(),
            current_change_id,
            &app.index,
            review_ctx.as_ref(),
        )
    } else {
        None
    };
    let mut watch_generation: u64 = 0;
    let mut in_flight_generation: Option<u64> = None;
    let mut next_watch = Instant::now() + WATCH_INTERVAL;

    let mut screen = Some(Screen::enter().context("Cannot enter the feedback viewer")?);
    let mut terminal = Some(Terminal::new(CrosstermBackend::new(io::stdout()))?);
    if let Some(term) = terminal.as_mut() {
        term.clear()?;
    }

    let mut hit_regions: Vec<HitRegion> = Vec::new();
    let mut dirty = true;

    loop {
        if screen
            .as_ref()
            .is_some_and(|s| s.stopped.load(Ordering::Relaxed))
        {
            break;
        }

        if let Some(worker) = watch_worker.as_ref() {
            let mut disconnected = false;
            loop {
                match worker.replies.try_recv() {
                    Ok(WatchReply::Switching {
                        generation,
                        change_id,
                        client: next_client,
                        review_ctx: next_ctx,
                        review_comments,
                        drafts,
                        status,
                    }) => {
                        if generation == watch_generation {
                            if let Some(next) = next_client {
                                active_client = next;
                            }
                            review_ctx = next_ctx;
                            let empty_index = FeedbackIndex {
                                version: feedback::INDEX_VERSION,
                                host: active_client.host.clone(),
                                repo: active_client.repo.clone(),
                                groups: Vec::new(),
                            };
                            app.set_current_revision(
                                Some(change_id),
                                empty_index,
                                review_ctx.as_ref().map(|c| c.pr.clone()),
                                review_comments,
                                drafts,
                            );
                            app.status = status;
                            dirty = true;
                        }
                    }
                    Ok(WatchReply::Switched {
                        generation,
                        change_id,
                        client: next_client,
                        index,
                        review_ctx: next_ctx,
                        review_comments,
                        drafts,
                        status,
                    }) => {
                        if in_flight_generation == Some(generation) {
                            in_flight_generation = None;
                            next_watch = Instant::now() + WATCH_INTERVAL;
                        }
                        if generation == watch_generation {
                            if let Some(next) = next_client {
                                active_client = next;
                            }
                            review_ctx = next_ctx;
                            app.set_current_revision(
                                Some(change_id),
                                index,
                                review_ctx.as_ref().map(|c| c.pr.clone()),
                                review_comments,
                                drafts,
                            );
                            app.status = status;
                            dirty = true;
                        }
                    }
                    Ok(WatchReply::DraftsSynced {
                        generation,
                        drafts,
                        review_comments,
                    }) => {
                        if in_flight_generation == Some(generation) {
                            in_flight_generation = None;
                            next_watch = Instant::now() + WATCH_INTERVAL;
                        }
                        if generation == watch_generation
                            && app.sync_drafts(drafts, review_comments)
                        {
                            dirty = true;
                        }
                    }
                    Ok(WatchReply::Error {
                        generation,
                        message,
                    }) => {
                        if in_flight_generation == Some(generation) {
                            in_flight_generation = None;
                            next_watch = Instant::now() + WATCH_INTERVAL;
                        }
                        if generation == watch_generation {
                            app.status = message;
                            dirty = true;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                watch_worker = None;
                in_flight_generation = None;
            }
        }

        if let Some(worker) = watch_worker.as_ref()
            && in_flight_generation.is_none()
            && Instant::now() >= next_watch
        {
            if worker
                .requests
                .send(WatchRequest::Check {
                    generation: watch_generation,
                })
                .is_ok()
            {
                in_flight_generation = Some(watch_generation);
            } else {
                watch_worker = None;
            }
        }

        if dirty && let Some(term) = terminal.as_mut() {
            hit_regions.clear();
            term.draw(|frame| {
                draw(frame, &active_client, &mut app, &mut hit_regions);
            })?;
            dirty = false;
        }

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }

        let mut pending: Option<PendingAction> = None;
        match event::read()? {
            Event::Resize(_, _) => dirty = true,
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if handle_key(&mut app, key, &mut pending) {
                    break;
                }
                dirty = true;
            }
            Event::Mouse(mouse) => {
                if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                    handle_click(
                        &mut app,
                        mouse.column,
                        mouse.row,
                        &hit_regions,
                        &mut pending,
                    );
                    dirty = true;
                } else if matches!(mouse.kind, MouseEventKind::ScrollDown) {
                    app.move_selection(1);
                    dirty = true;
                } else if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                    app.move_selection(-1);
                    dirty = true;
                }
            }
            _ => {}
        }

        if let Some(action) = pending {
            if matches!(action, PendingAction::Refresh)
                && let Some(worker) = watch_worker.as_ref()
            {
                watch_generation = watch_generation.wrapping_add(1);
                if worker
                    .requests
                    .send(WatchRequest::ForceRefresh {
                        generation: watch_generation,
                    })
                    .is_ok()
                {
                    in_flight_generation = Some(watch_generation);
                    app.status = "Refreshing from GitHub…".into();
                } else {
                    watch_worker = None;
                    in_flight_generation = None;
                }
                dirty = true;
                continue;
            }

            let checked_out = matches!(action, PendingAction::OpenCode { checkout: true, .. });
            let needs_terminal_suspend = matches!(action, PendingAction::EditOrReply);
            if needs_terminal_suspend {
                drop(terminal.take());
                drop(screen.take());
            }

            watch_generation = watch_generation.wrapping_add(1);
            let outcome = execute_action(
                &active_client,
                feedback_dir,
                &mut app,
                review_ctx.as_ref(),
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
                next_watch = Instant::now();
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
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => return true,
        KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => return true,
        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
        KeyCode::PageDown => app.detail_scroll = app.detail_scroll.saturating_add(5),
        KeyCode::PageUp => app.detail_scroll = app.detail_scroll.saturating_sub(5),
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.detail_scroll = app.detail_scroll.saturating_add(5);
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.detail_scroll = app.detail_scroll.saturating_sub(5);
        }
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => app.cycle_focus(false),
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => app.cycle_focus(true),
        KeyCode::Char(' ') | KeyCode::Enter if key.kind == KeyEventKind::Press => {
            *pending = app.focus_action();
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
        KeyCode::Char('c') | KeyCode::Char('d') if key.kind == KeyEventKind::Press => {
            *pending = Some(PendingAction::ClearOrRemove);
        }
        KeyCode::Char('a') if key.kind == KeyEventKind::Press => {
            app.include_all = !app.include_all;
            let keep = match app.selected() {
                Some(ListRow::Thread(t)) => Some(t.thread.id.clone()),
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
                && app.review_pr.is_none()
                && app.current_change_id.is_some() =>
        {
            app.show_whole_stack = !app.show_whole_stack;
            let keep = match app.selected() {
                Some(ListRow::Thread(t)) => Some(t.thread.id.clone()),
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

fn handle_click(
    app: &mut AppState,
    col: u16,
    row: u16,
    regions: &[HitRegion],
    pending: &mut Option<PendingAction>,
) {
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
                    }
                    app.selected_row = Some(*idx);
                    app.clamp_focus();
                }
                HitAction::ToggleRowResolve(idx) => {
                    if app.selected_row != Some(*idx) {
                        app.detail_scroll = 0;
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
                HitAction::Trigger(action) => {
                    *pending = Some(*action);
                }
            }
            return;
        }
    }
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

#[allow(clippy::too_many_arguments)]
fn execute_action(
    client: &Client,
    feedback_dir: &Path,
    app: &mut AppState,
    review_ctx: Option<&ReviewContext>,
    explicit_pr: Option<&str>,
    revset: Option<&str>,
    action: PendingAction,
    edit_fn: &mut impl FnMut(&Store, &str, &str) -> Result<String>,
) -> Result<String> {
    match action {
        PendingAction::Refresh => {
            let refreshed = if let Some(ctx) = review_ctx {
                let threads = client.fetch_review_threads(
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
                app.review_comments =
                    load_review_comments(&ctx.draft_dir, &ctx.pr).unwrap_or_default();
            }
            app.invalidate_detail_caches();
            app.rebuild_rows(None);
            Ok("Refreshed from GitHub.".into())
        }
        PendingAction::OpenCode {
            checkout,
            line_override,
        } => match app.selected().cloned() {
            Some(ListRow::Thread(item)) => {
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
                let loc = match line {
                    Some(l) => format!("{}:{l}", item.thread.path),
                    None => item.thread.path.clone(),
                };
                Ok(match warn {
                    Some(w) => format!("Opened {loc} in Zed. {w}"),
                    None => format!("Opened {loc} in Zed."),
                })
            }
            Some(ListRow::ReviewComment { comment, .. }) => {
                let line = line_override.or(Some(comment.line));
                let _ = feedback::open_in_zed(&client.root, None, &comment.path, line, false)?;
                Ok(format!(
                    "Opened {}:{} in Zed.",
                    comment.path,
                    line.unwrap_or(comment.line)
                ))
            }
            _ => Ok("Nothing selected.".into()),
        },
        PendingAction::EditOrReply => match app.selected().cloned() {
            Some(ListRow::Thread(item)) => {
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
            Some(ListRow::ReviewComment {
                comment_index,
                comment,
            }) => {
                let Some(ctx) = review_ctx else {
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
                app.review_comments = draft.comments;
                app.rebuild_rows(None);
                Ok(format!("Updated staged comment #{}.", resolved_index + 1))
            }
            _ => Ok("Nothing selected.".into()),
        },
        PendingAction::ToggleResolve => match app.selected().cloned() {
            Some(ListRow::Thread(item)) => {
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
        PendingAction::ClearOrRemove => match app.selected().cloned() {
            Some(ListRow::Thread(item)) => {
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
            Some(ListRow::ReviewComment {
                comment_index,
                comment,
            }) => {
                let Some(ctx) = review_ctx else {
                    return Ok("Not in review mode.".into());
                };
                let store = Store::at(&ctx.draft_dir)?;
                let mut draft = store.load()?.context("Review draft missing")?;
                draft.editable()?;
                let resolved_index =
                    resolve_comment_index(&draft.comments, comment_index, &comment)?;
                draft.comments.remove(resolved_index);
                store.save(&draft)?;
                app.review_comments = draft.comments;
                app.rebuild_rows(None);
                Ok(format!("Removed staged comment #{}.", resolved_index + 1))
            }
            _ => Ok("Nothing selected.".into()),
        },
    }
}

fn load_review_comments(draft_dir: &Path, pr: &PullRequest) -> Result<Vec<Comment>> {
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

fn build_title_bar(app: &AppState, title_area: Rect) -> (Line<'static>, Option<HitRegion>) {
    let staged_replies = app.all_drafts().filter(|d| d.has_reply()).count();
    let staged_resolves = app.all_drafts().filter(|d| d.resolve).count();
    let bold = Style::default().add_modifier(Modifier::BOLD);

    let pr_title = if let Some(ref pr) = app.review_pr {
        Some((
            " PR Review ",
            PrLink {
                number: pr.number,
                url: pr.url.clone(),
            },
            format!(
                " · {} staged comment{}, {} repl{}, {} resolve{} · Ctrl-Shift-X to publish ",
                app.review_comments.len(),
                if app.review_comments.len() == 1 {
                    ""
                } else {
                    "s"
                },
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

fn draw(frame: &mut Frame, client: &Client, app: &mut AppState, hit_regions: &mut Vec<HitRegion>) {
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
        hit_regions.push(hit);
    }

    let [list_area, detail_area] = if body_area.width >= 90 {
        Layout::horizontal([Constraint::Percentage(44), Constraint::Percentage(56)])
            .areas(body_area)
    } else {
        Layout::vertical([Constraint::Percentage(42), Constraint::Percentage(58)]).areas(body_area)
    };

    draw_list(frame, app, list_area, hit_regions);
    draw_detail(frame, client, app, detail_area, hit_regions);

    frame.render_widget(Paragraph::new(plain_status(&app.status)), status_area);
    let help = if app.review_pr.is_none() && app.current_change_id.is_some() {
        "j/k: list · Tab/h/l: focus · Space: trigger · o/O: open(/checkout) · r: reply · x: resolve · a: all · s: stack/PR · f: refresh · q: quit"
    } else {
        "j/k: list · Tab/h/l: focus · Space: trigger · o/O: open(/checkout) · r: reply/edit · x: resolve · a: all · f: refresh · q: quit"
    };
    frame.render_widget(
        Paragraph::new(help).style(Style::default().fg(Color::DarkGray)),
        help_area,
    );
}

fn draw_list(frame: &mut Frame, app: &mut AppState, area: Rect, hit_regions: &mut Vec<HitRegion>) {
    let block = Block::default().borders(Borders::ALL).title(" Threads ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    if app.rows.is_empty() {
        let empty_msg = if app.review_pr.is_none()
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

    for (offset, row_idx) in (app.list_scroll..app.rows.len())
        .take(visible_height)
        .enumerate()
    {
        let y = inner.y + offset as u16;
        let row_rect = Rect::new(inner.x, y, inner.width, 1);
        let is_selected = app.selected_row == Some(row_idx);

        match &app.rows[row_idx] {
            ListRow::Header(title) => {
                frame.render_widget(
                    Paragraph::new(Line::styled(
                        format!("▸ {title}"),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
                    row_rect,
                );
            }
            ListRow::ReviewComment {
                comment_index,
                comment,
            } => {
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
                frame.render_widget(Paragraph::new(line), row_rect);
                hit_regions.push(HitRegion {
                    rect: row_rect,
                    action: HitAction::SelectRow(row_idx),
                });
            }
            ListRow::Thread(item) => {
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

                let loc = match item.thread.effective_line() {
                    Some(l) => format!("{}:{l}", item.thread.path),
                    None => item.thread.path.clone(),
                };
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
                frame.render_widget(Paragraph::new(Line::from(spans)), text_rect);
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
}

fn render_thread_body_lines(
    item: &IndexedThread,
    draft: Option<&FeedbackDraft>,
) -> Vec<Line<'static>> {
    let file_ext = Path::new(&item.thread.path)
        .extension()
        .and_then(|e| e.to_str());
    let mut body_lines: Vec<Line<'static>> = Vec::new();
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
        body_lines.extend(render_markdown(
            &comment.body,
            "  ",
            Style::default(),
            file_ext,
        ));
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
            body_lines.extend(render_markdown(
                reply,
                "  ",
                Style::default().fg(Color::Green),
                file_ext,
            ));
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
    body_lines
}

fn render_review_comment_body_lines(comment_index: usize, comment: &Comment) -> Vec<Line<'static>> {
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
    body_lines.extend(render_markdown(
        &comment.body,
        "  ",
        Style::default(),
        file_ext,
    ));
    body_lines
}

fn draw_detail(
    frame: &mut Frame,
    client: &Client,
    app: &mut AppState,
    area: Rect,
    hit_regions: &mut Vec<HitRegion>,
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
        ListRow::Thread(item) => (item.thread.path.as_str(), item.thread.effective_line()),
        ListRow::ReviewComment { comment, .. } => (comment.path.as_str(), Some(comment.line)),
        ListRow::Header(_) => return,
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
            spans.push(Span::styled(
                format!(
                    "{} {:>4} │ ",
                    if sline.highlighted { ">" } else { " " },
                    sline.line_no
                ),
                marker_style,
            ));
            spans.extend(sline.spans.iter().cloned());
            frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
            hit_regions.push(HitRegion {
                rect: row_rect,
                action: HitAction::OpenSnippetLine(sline.line_no),
            });
        }
    }

    // 2. Action bar (keyboard-focusable via Tab/h/l + Space, and clickable).
    draw_action_bar(frame, app, selected, actions_area, hit_regions);

    // 3. Thread comments / staged reply / review comment body (cached Markdown preview).
    let body_lines = app
        .body_cache
        .as_ref()
        .map(|c| c.lines.clone())
        .unwrap_or_default();

    frame.render_widget(
        Paragraph::new(Text::from(body_lines))
            .wrap(Wrap { trim: false })
            .scroll((app.detail_scroll, 0)),
        comments_area,
    );
}

fn draw_action_bar(
    frame: &mut Frame,
    app: &AppState,
    selected: &ListRow,
    area: Rect,
    hit_regions: &mut Vec<HitRegion>,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let mut buttons: Vec<(&str, FocusTarget, PendingAction, Color)> = Vec::new();
    match selected {
        ListRow::Thread(item) => {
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
                buttons.push((
                    "[Clear]",
                    FocusTarget::RemoveOrClear,
                    PendingAction::ClearOrRemove,
                    Color::Red,
                ));
            }
        }
        ListRow::ReviewComment { .. } => {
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
        ListRow::Header(_) => return,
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

fn load_code_snippet(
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

fn compact_preview(body: &str, max_chars: usize) -> String {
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
        let loc = match item.thread.effective_line() {
            Some(l) => format!("{}:{l}", item.thread.path),
            None => item.thread.path.clone(),
        };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feedback::IndexedGroup;
    use crate::model::{ReviewThread, ThreadComment};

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
            None,
            Vec::new(),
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
            None,
            Vec::new(),
            Some("chg1".into()),
            false,
        );

        // Initially scoped to PR #10 (chg1): 1 header + 2 threads.
        assert_eq!(app.active_group().map(|g| g.pr_number), Some(10));
        assert_eq!(app.rows.len(), 3);
        assert!(matches!(
            app.selected(),
            Some(ListRow::Thread(t)) if t.pr_number == 10 && t.thread.id == "PRRT_1"
        ));

        // Move workspace to PR #11 (chg2): 1 header + 1 thread.
        app.set_current_revision(
            Some("chg2".into()),
            index.clone(),
            None,
            Vec::new(),
            HashMap::new(),
        );
        assert_eq!(app.active_group().map(|g| g.pr_number), Some(11));
        assert_eq!(app.rows.len(), 2);
        assert!(matches!(
            app.selected(),
            Some(ListRow::Thread(t)) if t.pr_number == 11 && t.thread.id == "PRRT_3"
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
            Some(ListRow::Thread(t)) if t.thread.id == "PRRT_3"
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
            None,
            Vec::new(),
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
            None,
            Vec::new(),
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
            Some(pr),
            Vec::new(),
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
}
