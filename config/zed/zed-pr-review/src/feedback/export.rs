//! Export review feedback (GitHub summaries/threads + local drafts) as Markdown.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;

use super::{FeedbackDraft, FeedbackIndex, INDEX_VERSION, IndexedGroup, MAX_FETCH_CONCURRENCY};
use crate::github::Client;
use crate::model::{Comment, ReviewThread};
use crate::review_stack::{self, ReviewEntry};
use crate::store::load_draft_readonly;

/// Load all pending local inline review comments under `state` for `host`/`repo`,
/// keyed by PR number.
pub fn load_local_review_drafts(
    state: &Path,
    host: &str,
    repo: &str,
) -> HashMap<u64, Vec<Comment>> {
    let mut map: HashMap<u64, Vec<Comment>> = HashMap::new();
    let Ok(entries) = fs::read_dir(state) else {
        return map;
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.is_dir()
                && !matches!(
                    path.file_name().and_then(|n| n.to_str()),
                    Some("workspace" | "reviews" | "feedback")
                )
        })
        .collect();
    dirs.sort();

    for dir in dirs {
        let Ok(Some(draft)) = load_draft_readonly(&dir) else {
            continue;
        };
        if !draft.pr.host.eq_ignore_ascii_case(host) || !draft.pr.repo.eq_ignore_ascii_case(repo) {
            continue;
        }
        let pending = draft.pending_comments();
        if !pending.is_empty() {
            map.entry(draft.pr.number)
                .or_default()
                .extend(pending.iter().cloned());
        }
    }
    map
}

/// Fetch GitHub review summaries and threads for every PR in the active local
/// review stack in bottom-to-top topological order.
pub fn fetch_review_stack_feedback(
    root: &Path,
    git_dir: &Path,
    state: &Path,
) -> Result<FeedbackIndex> {
    let entries = review_stack::load_ordered_entries(state);
    let Some(first) = entries.first() else {
        return Ok(FeedbackIndex {
            version: INDEX_VERSION,
            host: String::new(),
            repo: String::new(),
            groups: Vec::new(),
        });
    };
    let host = first.pr.host.clone();
    let repo = first.pr.repo.clone();

    let groups = if entries.len() <= 1 {
        let mut out = Vec::with_capacity(entries.len());
        for entry in &entries {
            out.push(fetch_review_entry_group(root, git_dir, entry)?);
        }
        out
    } else {
        let next_idx = AtomicUsize::new(0);
        let results: Mutex<Vec<Option<Result<IndexedGroup>>>> =
            Mutex::new((0..entries.len()).map(|_| None).collect());
        let workers = entries.len().min(MAX_FETCH_CONCURRENCY);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= entries.len() {
                            break;
                        }
                        let res = fetch_review_entry_group(root, git_dir, &entries[idx]);
                        if let Ok(mut guard) = results.lock() {
                            guard[idx] = Some(res);
                        }
                    }
                });
            }
        });
        let mut out = Vec::with_capacity(entries.len());
        for slot in results.into_inner().expect("fetch results mutex poisoned") {
            out.push(slot.expect("review entry fetch slot missing")?);
        }
        out
    };

    Ok(FeedbackIndex {
        version: INDEX_VERSION,
        host,
        repo,
        groups,
    })
}

fn fetch_review_entry_group(
    root: &Path,
    git_dir: &Path,
    entry: &ReviewEntry,
) -> Result<IndexedGroup> {
    let client = Client {
        root: root.to_path_buf(),
        git_dir: git_dir.to_path_buf(),
        host: entry.pr.host.clone(),
        repo: entry.pr.repo.clone(),
        reviewer: entry.pr.reviewer.clone(),
    };
    let (reviews, threads) =
        client.fetch_review_feedback(entry.pr.number, &entry.pr.head_ref, &entry.pr.head_sha)?;
    Ok(IndexedGroup {
        bookmark: entry.pr.head_ref.clone(),
        change_id: entry.change_id.clone(),
        commit_id: entry.commit_id.clone(),
        pr_number: entry.pr.number,
        pr_title: entry.pr.title.clone(),
        pr_url: entry.pr.url.clone(),
        head_sha: entry.pr.head_sha.clone(),
        reviews,
        threads,
    })
}

/// Build an offline `FeedbackIndex` skeleton from the active local review stack
/// when no cached `feedback/index.json` exists.
pub fn offline_review_stack_index(state: &Path) -> Option<FeedbackIndex> {
    let entries = review_stack::load_ordered_entries(state);
    let first = entries.first()?;
    let host = first.pr.host.clone();
    let repo = first.pr.repo.clone();
    let groups = entries
        .into_iter()
        .map(|entry| IndexedGroup {
            bookmark: entry.pr.head_ref,
            change_id: entry.change_id,
            commit_id: entry.commit_id,
            pr_number: entry.pr.number,
            pr_title: entry.pr.title,
            pr_url: entry.pr.url,
            head_sha: entry.pr.head_sha,
            reviews: Vec::new(),
            threads: Vec::new(),
        })
        .collect();
    Some(FeedbackIndex {
        version: INDEX_VERSION,
        host,
        repo,
        groups,
    })
}

fn format_thread_location(thread: &ReviewThread) -> String {
    match (thread.start_line, thread.effective_line()) {
        (Some(start), Some(end)) if start != end => format!("{}:{start}-{end}", thread.path),
        (_, Some(line)) => format!("{}:{line}", thread.path),
        _ => thread.path.clone(),
    }
}

fn format_comment_location(comment: &Comment) -> String {
    if comment.start_line != comment.line {
        format!("{}:{}-{}", comment.path, comment.start_line, comment.line)
    } else {
        format!("{}:{}", comment.path, comment.line)
    }
}

/// Render GitHub review summaries, review threads, local feedback reply/resolve drafts,
/// and local inline review draft comments as Markdown suitable for agent handoff.
pub fn render_export_markdown(
    index: &FeedbackIndex,
    feedback_drafts: &HashMap<(u64, String), FeedbackDraft>,
    local_comments: &HashMap<u64, Vec<Comment>>,
    include_all: bool,
) -> String {
    let mut sections: Vec<String> = vec!["# Review feedback".to_owned()];

    if index.groups.is_empty() {
        sections.push("_No open pull requests found in the current stack._".to_owned());
        return format!("{}\n", sections.join("\n\n"));
    }

    for group in &index.groups {
        sections.push(format!("## Branch: `{}`", group.bookmark));
        sections.push(format!("Sha: {}", group.head_sha));

        let mut has_content = false;

        for review in &group.reviews {
            let body = review.body.trim();
            if body.is_empty() {
                continue;
            }
            has_content = true;
            let header = if review.state.trim().is_empty() {
                format!("### Summary (@{})", review.author)
            } else {
                format!("### Summary (@{}, {})", review.author, review.state)
            };
            sections.push(header);
            sections.push(body.to_owned());
        }

        for thread in &group.threads {
            if !include_all && thread.is_resolved {
                continue;
            }
            has_content = true;

            let draft = feedback_drafts.get(&(group.pr_number, thread.id.clone()));
            let mut tags = Vec::new();
            if thread.is_outdated {
                tags.push("outdated");
            }
            if thread.is_resolved {
                tags.push("resolved");
            }
            if draft.is_some_and(|d| d.resolve) {
                tags.push("staged resolve");
            }

            let loc = format_thread_location(thread);
            if tags.is_empty() {
                sections.push(format!("### `{loc}`"));
            } else {
                sections.push(format!("### `{loc}` ({})", tags.join(", ")));
            }

            for comment in &thread.comments {
                let body = comment.body.trim();
                if body.is_empty() {
                    continue;
                }
                sections.push(format!("**@{}**:\n\n{body}", comment.author));
            }

            if let Some(d) = draft {
                if let Some(reply) = d
                    .reply_body
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let label = if d.reply_agent {
                        "Local draft reply (agent)"
                    } else {
                        "Local draft reply"
                    };
                    sections.push(format!("**{label}**:\n\n{reply}"));
                }
                if d.resolve {
                    sections.push("_Local draft: marked to resolve._".to_owned());
                }
            }
        }

        if let Some(comments) = local_comments.get(&group.pr_number) {
            for comment in comments {
                let body = comment.body.trim();
                if body.is_empty() {
                    continue;
                }
                has_content = true;
                let loc = format_comment_location(comment);
                let tag = if comment.agent {
                    "local draft, agent"
                } else {
                    "local draft"
                };
                sections.push(format!("### `{loc}` ({tag})"));
                sections.push(body.to_owned());
            }
        }

        if !has_content {
            sections.push("_No review feedback._".to_owned());
        }
    }

    format!("{}\n", sections.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PullRequest, ReviewSummary, ThreadComment};
    use crate::store::{Draft, Store, draft_key};
    use tempfile::TempDir;

    fn sample_thread(id: &str, path: &str, line: u32, resolved: bool) -> ReviewThread {
        ReviewThread {
            id: id.into(),
            is_resolved: resolved,
            is_outdated: false,
            is_collapsed: false,
            path: path.into(),
            line: Some(line),
            original_line: Some(line),
            start_line: None,
            diff_side: "RIGHT".into(),
            comments: vec![ThreadComment {
                id: format!("{id}-c1"),
                database_id: Some(1),
                author: "reviewer".into(),
                body: format!("Comment on {path}:{line}."),
                created_at: "2026-01-01T00:00:00Z".into(),
                url: "https://github.com/org/repo/pull/1#discussion_r1".into(),
            }],
            pr_number: 1,
            bookmark: "branch1".into(),
            head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        }
    }

    #[test]
    fn renders_github_summaries_threads_and_local_drafts_by_branch() {
        let mut t1 = sample_thread("T1", "src/a.rs", 12, false);
        t1.start_line = Some(10);
        t1.is_outdated = true;
        t1.comments.push(ThreadComment {
            id: "T1-c2".into(),
            database_id: Some(2),
            author: "author".into(),
            body: "Good catch, will fix.".into(),
            created_at: "2026-01-01T00:05:00Z".into(),
            url: "https://github.com/org/repo/pull/1#discussion_r2".into(),
        });
        let t2 = sample_thread("T2", "src/a.rs", 30, true);

        let index = FeedbackIndex {
            version: INDEX_VERSION,
            host: "github.com".into(),
            repo: "org/repo".into(),
            groups: vec![
                IndexedGroup {
                    bookmark: "branch1".into(),
                    change_id: "chg1".into(),
                    commit_id: "com1".into(),
                    pr_number: 1,
                    pr_title: "First PR".into(),
                    pr_url: "https://github.com/org/repo/pull/1".into(),
                    head_sha: "1111111111111111111111111111111111111111".into(),
                    reviews: vec![ReviewSummary {
                        id: "PRR_1".into(),
                        author: "reviewer".into(),
                        state: "CHANGES_REQUESTED".into(),
                        body: "Overall looks good, please tighten error handling.".into(),
                        submitted_at: "2026-01-01T00:00:00Z".into(),
                        url: "https://github.com/org/repo/pull/1#pullrequestreview-1".into(),
                    }],
                    threads: vec![t1.clone(), t2],
                },
                IndexedGroup {
                    bookmark: "branch2".into(),
                    change_id: "chg2".into(),
                    commit_id: "com2".into(),
                    pr_number: 2,
                    pr_title: "Second PR".into(),
                    pr_url: "https://github.com/org/repo/pull/2".into(),
                    head_sha: "2222222222222222222222222222222222222222".into(),
                    reviews: vec![],
                    threads: vec![],
                },
            ],
        };

        let mut fb_draft = FeedbackDraft::from_thread("github.com", "org/repo", &t1);
        fb_draft.reply_body = Some("Updated to return an explicit error.".into());
        fb_draft.reply_agent = true;
        fb_draft.resolve = true;
        let mut feedback_drafts = HashMap::new();
        feedback_drafts.insert((1, "T1".to_owned()), fb_draft);

        let mut local_comments = HashMap::new();
        local_comments.insert(
            1,
            vec![Comment {
                path: "src/b.rs".into(),
                start_line: 5,
                line: 5,
                column: 1,
                selected_text: "let x = 1;".into(),
                body: "Rename `x` to something descriptive.".into(),
                agent: false,
            }],
        );

        let md = render_export_markdown(&index, &feedback_drafts, &local_comments, false);
        assert!(md.starts_with("# Review feedback\n\n## Branch: `branch1`\n\nSha: 1111111111111111111111111111111111111111\n"));
        assert!(md.contains("### Summary (@reviewer, CHANGES_REQUESTED)\n\nOverall looks good, please tighten error handling."));
        assert!(md.contains("### `src/a.rs:10-12` (outdated, staged resolve)"));
        assert!(md.contains("**@reviewer**:\n\nComment on src/a.rs:12."));
        assert!(md.contains("**@author**:\n\nGood catch, will fix."));
        assert!(
            md.contains("**Local draft reply (agent)**:\n\nUpdated to return an explicit error.")
        );
        assert!(md.contains("_Local draft: marked to resolve._"));
        assert!(
            md.contains("### `src/b.rs:5` (local draft)\n\nRename `x` to something descriptive.")
        );
        assert!(
            !md.contains("src/a.rs:30"),
            "resolved thread should be omitted when include_all=false"
        );
        assert!(md.contains("## Branch: `branch2`\n\nSha: 2222222222222222222222222222222222222222\n\n_No review feedback._\n"));

        let md_all = render_export_markdown(&index, &feedback_drafts, &local_comments, true);
        assert!(md_all.contains("### `src/a.rs:30` (resolved)"));
    }

    #[test]
    fn loads_local_review_drafts_matching_host_and_repo() {
        let temp = TempDir::new().unwrap();
        let state = temp.path();

        let pr1 = PullRequest {
            host: "github.com".into(),
            repo: "org/repo".into(),
            number: 10,
            url: "https://github.com/org/repo/pull/10".into(),
            title: "PR 10".into(),
            head_sha: "1111111111111111111111111111111111111111".into(),
            base_sha: "0000000000000000000000000000000000000000".into(),
            head_repo: "org/repo".into(),
            head_ref: "branch1".into(),
            author: "alice".into(),
            reviewer: "bob".into(),
        };
        let mut draft = Draft::new(pr1.clone());
        draft.comments.push(Comment {
            path: "src/lib.rs".into(),
            start_line: 3,
            line: 4,
            column: 1,
            selected_text: "fn f()".into(),
            body: "Local comment".into(),
            agent: true,
        });
        let store = Store::at(&state.join(draft_key(&pr1))).unwrap();
        store.save(&draft).unwrap();

        let other_pr = PullRequest {
            repo: "other/repo".into(),
            ..pr1
        };
        let mut other_draft = Draft::new(other_pr.clone());
        other_draft.comments.push(Comment {
            path: "src/other.rs".into(),
            start_line: 1,
            line: 1,
            column: 1,
            selected_text: "x".into(),
            body: "Should not appear".into(),
            agent: false,
        });
        let other_store = Store::at(&state.join(draft_key(&other_pr))).unwrap();
        other_store.save(&other_draft).unwrap();

        let loaded = load_local_review_drafts(state, "github.com", "org/repo");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[&10].len(), 1);
        assert_eq!(loaded[&10][0].body, "Local comment");
        assert!(loaded[&10][0].agent);
    }
}
