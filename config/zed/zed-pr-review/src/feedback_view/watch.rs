use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;

use crate::feedback::{self, FeedbackIndex, IndexedGroup};
use crate::github::Client;
use crate::model::Comment;
use crate::push;
use crate::review_stack;
use crate::tui::plain_status;

use super::ReviewContext;
use super::state::{
    DraftMap, ViewMode, load_nested_draft_map, load_review_comments, short_change_id,
};

const WATCH_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FeedbackDirFingerprint {
    dir_mtime: Option<SystemTime>,
    entries: Vec<(OsString, Option<SystemTime>, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReviewDraftFingerprint {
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

pub(super) enum WatchRequest {
    Check { generation: u64 },
    ForceRefresh { generation: u64 },
}

pub(super) enum WatchReply {
    Switching {
        generation: u64,
        change_id: String,
        client: Option<Client>,
        mode: ViewMode,
        drafts: DraftMap,
        status: String,
    },
    Switched {
        generation: u64,
        change_id: String,
        client: Option<Client>,
        index: FeedbackIndex,
        mode: ViewMode,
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

pub(super) struct WatchCoordinator {
    worker: Option<WatchWorkerHandle>,
    generation: u64,
    in_flight_generation: Option<u64>,
    next_watch: Instant,
}

impl WatchCoordinator {
    pub(super) fn spawn(
        default_client: Client,
        state_dir: PathBuf,
        feedback_dir: PathBuf,
        initial_change_id: Option<String>,
        initial_index: &FeedbackIndex,
        review_ctx: Option<&ReviewContext>,
    ) -> Self {
        let worker = spawn_watch_worker(
            default_client,
            state_dir,
            feedback_dir,
            initial_change_id,
            initial_index,
            review_ctx,
        );
        Self {
            worker,
            generation: 0,
            in_flight_generation: None,
            next_watch: Instant::now() + WATCH_INTERVAL,
        }
    }

    pub(super) fn disabled() -> Self {
        Self {
            worker: None,
            generation: 0,
            in_flight_generation: None,
            next_watch: Instant::now() + WATCH_INTERVAL,
        }
    }

    pub(super) fn has_worker(&self) -> bool {
        self.worker.is_some()
    }

    pub(super) fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    pub(super) fn schedule_immediate_check(&mut self) {
        self.next_watch = Instant::now();
    }

    pub(super) fn request_force_refresh(&mut self) -> bool {
        if self.worker.is_none() {
            return false;
        }
        self.bump_generation();
        let generation = self.generation;
        let sent = self.worker.as_ref().is_some_and(|w| {
            w.requests
                .send(WatchRequest::ForceRefresh { generation })
                .is_ok()
        });
        if sent {
            self.in_flight_generation = Some(generation);
            true
        } else {
            self.worker = None;
            self.in_flight_generation = None;
            false
        }
    }

    pub(super) fn maybe_schedule_check(&mut self) {
        if let Some(worker) = self.worker.as_ref()
            && self.in_flight_generation.is_none()
            && Instant::now() >= self.next_watch
        {
            if worker
                .requests
                .send(WatchRequest::Check {
                    generation: self.generation,
                })
                .is_ok()
            {
                self.in_flight_generation = Some(self.generation);
            } else {
                self.worker = None;
            }
        }
    }

    pub(super) fn poll_replies(&mut self) -> Vec<WatchReply> {
        let mut ready = Vec::new();
        let Some(worker) = self.worker.as_ref() else {
            return ready;
        };
        let mut disconnected = false;
        loop {
            match worker.replies.try_recv() {
                Ok(reply) => {
                    let (generation, finishes_request) = match &reply {
                        WatchReply::Switching { generation, .. } => (*generation, false),
                        WatchReply::Switched { generation, .. }
                        | WatchReply::DraftsSynced { generation, .. }
                        | WatchReply::Error { generation, .. } => (*generation, true),
                    };
                    if finishes_request && self.in_flight_generation == Some(generation) {
                        self.in_flight_generation = None;
                        self.next_watch = Instant::now() + WATCH_INTERVAL;
                    }
                    if generation == self.generation {
                        ready.push(reply);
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
            self.worker = None;
            self.in_flight_generation = None;
        }
        ready
    }
}

pub(super) struct WatchWorkerState {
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
                    mode: ViewMode::Review {
                        ctx: Box::new(ctx),
                        comments: review_comments,
                    },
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
                mode: ViewMode::Review {
                    ctx: Box::new(ctx.clone()),
                    comments: review_comments.clone(),
                },
                drafts: drafts.clone(),
                status: loading_msg,
            });

            match pr_client.fetch_review_feedback(
                entry.pr.number,
                &entry.pr.head_ref,
                &entry.pr.head_sha,
            ) {
                Ok((reviews, threads)) => {
                    self.last_change_id = Some(rev.change_id.clone());
                    let group = IndexedGroup {
                        bookmark: entry.pr.head_ref.clone(),
                        change_id: entry.change_id.clone(),
                        commit_id: entry.commit_id.clone(),
                        pr_number: entry.pr.number,
                        pr_title: entry.pr.title.clone(),
                        pr_url: entry.pr.url.clone(),
                        head_sha: entry.pr.head_sha.clone(),
                        reviews,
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
                        mode: ViewMode::Review {
                            ctx: Box::new(ctx),
                            comments: review_comments,
                        },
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
                mode: ViewMode::OwnStack,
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
                mode: ViewMode::OwnStack,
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
            mode: ViewMode::OwnStack,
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
                    mode: ViewMode::OwnStack,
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
