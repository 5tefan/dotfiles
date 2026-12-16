//! Background unresolved-thread badge worker for `stack --watch`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::github::{self, Client, PollBackoff};
use crate::model::PrLink;
use crate::push;

const BADGE_POLL_INTERVAL: Duration = Duration::from_secs(90);
const MAX_BOOKMARKS_PER_QUERY: usize = 25;

pub enum ThreadBadgeRequest {
    UpdateCommits(Vec<String>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadBadgeSnapshot {
    pub counts: HashMap<String, usize>,
    pub pr_links: HashMap<String, PrLink>,
}

impl ThreadBadgeSnapshot {
    fn is_empty(&self) -> bool {
        self.counts.is_empty() && self.pr_links.is_empty()
    }
}

pub struct ThreadBadgeHandle {
    pub requests: mpsc::Sender<ThreadBadgeRequest>,
    pub replies: mpsc::Receiver<ThreadBadgeSnapshot>,
}

/// Spawn a background worker that polls unresolved GitHub review thread counts
/// for your own bookmarked revisions visible in `jj l`. Never blocks `jj l`.
pub fn spawn_badge_worker(root: &Path) -> Option<ThreadBadgeHandle> {
    let root = root.to_owned();
    let (requests, jobs) = mpsc::channel();
    let (results, replies) = mpsc::channel();
    std::thread::Builder::new()
        .name("thread-badges".into())
        .spawn(move || run_badge_worker(&root, jobs, results))
        .ok()?;
    Some(ThreadBadgeHandle { requests, replies })
}

fn run_badge_worker(
    root: &Path,
    jobs: mpsc::Receiver<ThreadBadgeRequest>,
    results: mpsc::Sender<ThreadBadgeSnapshot>,
) {
    let mut git_dir: Option<PathBuf> = None;
    let mut client: Option<Client> = None;
    let mut visible_commits: HashSet<String> = HashSet::new();
    let mut last_polled_bookmarks: BTreeSet<String> = BTreeSet::new();
    let mut counts_by_bookmark: HashMap<String, usize> = HashMap::new();
    let mut pr_links_by_bookmark: HashMap<String, PrLink> = HashMap::new();
    let mut last_sent = ThreadBadgeSnapshot::default();
    let mut last_poll: Option<Instant> = None;
    let mut backoff = PollBackoff::new(BADGE_POLL_INTERVAL);

    loop {
        let interval = backoff.interval();
        let timeout = match last_poll {
            None => interval,
            Some(last) => interval.saturating_sub(last.elapsed()),
        };
        let mut updated = false;
        match jobs.recv_timeout(timeout) {
            Ok(ThreadBadgeRequest::UpdateCommits(commits)) => {
                visible_commits = commits.into_iter().collect();
                updated = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        while let Ok(ThreadBadgeRequest::UpdateCommits(commits)) = jobs.try_recv() {
            visible_commits = commits.into_iter().collect();
            updated = true;
        }

        if visible_commits.is_empty() {
            continue;
        }

        if git_dir.is_none() {
            git_dir = github::workspace_git_dir(root).ok();
        }
        let Some(ref gd) = git_dir else {
            backoff.record_failure(false);
            last_poll = Some(Instant::now());
            continue;
        };

        let Ok(pushed_bms) = push::local_pushed_bookmarks(root, gd) else {
            backoff.record_failure(false);
            last_poll = Some(Instant::now());
            continue;
        };
        let visible_bms: BTreeMap<String, String> = pushed_bms
            .into_iter()
            .filter(|(_, commit_id)| visible_commits.contains(commit_id))
            .collect();

        if updated {
            let mapped =
                map_snapshot_to_commits(&visible_bms, &counts_by_bookmark, &pr_links_by_bookmark);
            if mapped != last_sent {
                if results.send(mapped.clone()).is_err() {
                    break;
                }
                last_sent = mapped;
            }
        }

        let visible_bm_names: BTreeSet<String> = visible_bms.keys().cloned().collect();
        let due = last_poll.is_none_or(|t| t.elapsed() >= backoff.interval());
        let bms_changed = visible_bm_names != last_polled_bookmarks;
        if !due && !(bms_changed && !backoff.is_backed_off()) {
            continue;
        }

        last_poll = Some(Instant::now());
        last_polled_bookmarks = visible_bm_names;

        if visible_bms.is_empty() {
            if !last_sent.is_empty() {
                let empty = ThreadBadgeSnapshot::default();
                if results.send(empty.clone()).is_err() {
                    break;
                }
                last_sent = empty;
            }
            continue;
        }

        if client.is_none() {
            match github::with_background_deadlines(|| Client::for_ci(root)) {
                Ok(gh) => client = Some(gh),
                Err(err) => {
                    backoff.record_failure(github::is_rate_limit_error(&err));
                    continue;
                }
            }
        }
        let Some(ref gh) = client else {
            continue;
        };

        let bookmarks: Vec<String> = visible_bms.keys().cloned().collect();
        match github::with_background_deadlines(|| fetch_bookmark_pr_metadata(gh, &bookmarks)) {
            Ok((next_counts, next_pr_links, remaining)) => {
                backoff.record_success(remaining);
                counts_by_bookmark = next_counts;
                pr_links_by_bookmark = next_pr_links;
                let mapped = map_snapshot_to_commits(
                    &visible_bms,
                    &counts_by_bookmark,
                    &pr_links_by_bookmark,
                );
                if mapped != last_sent {
                    if results.send(mapped.clone()).is_err() {
                        break;
                    }
                    last_sent = mapped;
                }
            }
            Err(err) => {
                backoff.record_failure(github::is_rate_limit_error(&err));
            }
        }
    }
}

fn map_snapshot_to_commits(
    visible_bms: &BTreeMap<String, String>,
    counts_by_bookmark: &HashMap<String, usize>,
    pr_links_by_bookmark: &HashMap<String, PrLink>,
) -> ThreadBadgeSnapshot {
    let mut out = ThreadBadgeSnapshot::default();
    for (bm, commit_id) in visible_bms {
        if let Some(&count) = counts_by_bookmark.get(bm)
            && count > 0
        {
            *out.counts.entry(commit_id.clone()).or_insert(0) += count;
        }
        if let Some(link) = pr_links_by_bookmark.get(bm) {
            out.pr_links
                .entry(commit_id.clone())
                .or_insert_with(|| link.clone());
        }
    }
    out
}

fn build_thread_counts_query(
    owner: &str,
    name: &str,
    bookmarks: &[String],
) -> (String, serde_json::Value) {
    let mut var_decls = String::from("$owner: String!, $name: String!");
    let mut fields = String::new();
    let mut vars = serde_json::Map::with_capacity(bookmarks.len() + 2);
    vars.insert("owner".into(), json!(owner));
    vars.insert("name".into(), json!(name));
    for (idx, bookmark) in bookmarks.iter().enumerate() {
        var_decls.push_str(&format!(", $b{idx}: String!"));
        fields.push_str(&format!(
            " b{idx}: pullRequests(headRefName: $b{idx}, states: [OPEN], first: 5) {{ nodes {{ number url headRepositoryOwner {{ login }} author {{ login }} reviewThreads(first: 100) {{ nodes {{ isResolved }} }} }} }}"
        ));
        vars.insert(format!("b{idx}"), json!(bookmark));
    }
    let query = format!(
        "query({var_decls}) {{ viewer {{ login }} rateLimit {{ remaining }} repository(owner: $owner, name: $name) {{{fields} }} }}"
    );
    (query, serde_json::Value::Object(vars))
}

fn parse_thread_counts_response(
    response: &serde_json::Value,
    owner: &str,
    bookmarks: &[String],
) -> Result<(HashMap<String, usize>, HashMap<String, PrLink>, Option<u64>)> {
    let (rate_limited, remaining) = github::graphql_rate_limit_status(response);
    if rate_limited {
        bail!("GitHub GraphQL API rate limit exceeded");
    }
    let Some(data) = response.get("data") else {
        bail!("Missing data in GraphQL thread-counts response");
    };
    let Some(viewer) = data
        .get("viewer")
        .and_then(|v| v.get("login"))
        .and_then(|l| l.as_str())
    else {
        bail!("Missing viewer login in GraphQL thread-counts response");
    };
    let Some(repo) = data.get("repository").and_then(|r| r.as_object()) else {
        bail!("Missing repository in GraphQL thread-counts response");
    };

    let mut counts = HashMap::new();
    let mut pr_links = HashMap::new();
    for (idx, bookmark) in bookmarks.iter().enumerate() {
        let alias = format!("b{idx}");
        let Some(nodes) = repo
            .get(&alias)
            .and_then(|prs| prs.get("nodes"))
            .and_then(|n| n.as_array())
        else {
            continue;
        };
        let is_same_repo = |pr: &&serde_json::Value| {
            pr.get("headRepositoryOwner")
                .and_then(|o| o.get("login"))
                .and_then(|l| l.as_str())
                .is_some_and(|login| login.eq_ignore_ascii_case(owner))
        };
        let is_own_author = |pr: &&serde_json::Value| {
            pr.get("author")
                .and_then(|a| a.get("login"))
                .and_then(|l| l.as_str())
                .is_some_and(|login| login.eq_ignore_ascii_case(viewer))
        };
        let own_pr = nodes
            .iter()
            .find(|pr| is_same_repo(pr) && is_own_author(pr));
        if let Some(pr) = own_pr
            && let Some(threads) = pr
                .get("reviewThreads")
                .and_then(|t| t.get("nodes"))
                .and_then(|n| n.as_array())
        {
            let unresolved = threads
                .iter()
                .filter(|t| t.get("isResolved").and_then(|v| v.as_bool()) == Some(false))
                .count();
            if unresolved > 0 {
                counts.insert(bookmark.clone(), unresolved);
            }
        }
        let extract_link = |pr: &serde_json::Value| -> Option<PrLink> {
            let number = pr.get("number").and_then(|n| n.as_u64())?;
            let url = pr
                .get("url")
                .and_then(|u| u.as_str())
                .filter(|u| crate::log_data::is_valid_pr_url(u))?
                .to_owned();
            Some(PrLink { number, url })
        };
        if let Some(link) = own_pr
            .and_then(extract_link)
            .or_else(|| nodes.iter().filter(is_same_repo).find_map(extract_link))
        {
            pr_links.insert(bookmark.clone(), link);
        }
    }
    Ok((counts, pr_links, remaining))
}

fn fetch_bookmark_pr_metadata(
    client: &Client,
    bookmarks: &[String],
) -> Result<(HashMap<String, usize>, HashMap<String, PrLink>, Option<u64>)> {
    let (owner, name) = client
        .repo
        .split_once('/')
        .context("Repository must be OWNER/REPO")?;
    let mut all_counts = HashMap::new();
    let mut all_pr_links = HashMap::new();
    let mut min_remaining: Option<u64> = None;

    for chunk in bookmarks.chunks(MAX_BOOKMARKS_PER_QUERY) {
        let (query, vars) = build_thread_counts_query(owner, name, chunk);
        let response = client.graphql(&query, &vars)?;
        let (chunk_counts, chunk_pr_links, remaining) =
            parse_thread_counts_response(&response, owner, chunk)?;
        all_counts.extend(chunk_counts);
        all_pr_links.extend(chunk_pr_links);
        if let Some(rem) = remaining {
            min_remaining = Some(min_remaining.map_or(rem, |prev| prev.min(rem)));
        }
    }

    Ok((all_counts, all_pr_links, min_remaining))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batched_thread_counts_query_filters_own_same_repo_prs_and_detects_rate_limit() {
        let bookmarks = vec![
            "feat-a".to_owned(),
            "feat-b".to_owned(),
            "feat-c".to_owned(),
        ];
        let (query, vars) = build_thread_counts_query("org", "repo", &bookmarks);
        assert!(query.contains("viewer { login }"));
        assert!(query.contains("rateLimit { remaining }"));
        assert!(query.contains("b0: pullRequests(headRefName: $b0, states: [OPEN], first: 5)"));
        assert!(query.contains("b2: pullRequests(headRefName: $b2, states: [OPEN], first: 5)"));
        assert_eq!(vars["owner"], "org");
        assert_eq!(vars["name"], "repo");
        assert_eq!(vars["b0"], "feat-a");
        assert_eq!(vars["b2"], "feat-c");

        let response = json!({
            "data": {
                "viewer": { "login": "stefan" },
                "rateLimit": { "remaining": 4800 },
                "repository": {
                    "b0": {
                        "nodes": [
                            {
                                "number": 99,
                                "url": "https://github.com/org/repo/pull/99",
                                "headRepositoryOwner": { "login": "fork-user" },
                                "author": { "login": "stefan" },
                                "reviewThreads": { "nodes": [{ "isResolved": false }] }
                            },
                            {
                                "number": 101,
                                "url": "https://github.com/org/repo/pull/101",
                                "headRepositoryOwner": { "login": "org" },
                                "author": { "login": "Stefan" },
                                "reviewThreads": {
                                    "nodes": [
                                        { "isResolved": false },
                                        { "isResolved": true },
                                        { "isResolved": false }
                                    ]
                                }
                            }
                        ]
                    },
                    "b1": {
                        "nodes": [
                            {
                                "number": 202,
                                "url": "https://github.com/org/repo/pull/202",
                                "headRepositoryOwner": { "login": "org" },
                                "author": { "login": "someone-else" },
                                "reviewThreads": { "nodes": [{ "isResolved": false }] }
                            }
                        ]
                    },
                    "b2": { "nodes": [] }
                }
            }
        });
        let (counts, pr_links, remaining) =
            parse_thread_counts_response(&response, "org", &bookmarks).unwrap();
        assert_eq!(remaining, Some(4800));
        assert_eq!(counts.get("feat-a"), Some(&2));
        assert_eq!(counts.get("feat-b"), None);
        assert_eq!(counts.get("feat-c"), None);
        assert_eq!(
            pr_links.get("feat-a"),
            Some(&PrLink {
                number: 101,
                url: "https://github.com/org/repo/pull/101".into(),
            })
        );
        assert_eq!(
            pr_links.get("feat-b"),
            Some(&PrLink {
                number: 202,
                url: "https://github.com/org/repo/pull/202".into(),
            })
        );
        assert_eq!(pr_links.get("feat-c"), None);

        let limited = json!({
            "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded" }]
        });
        let err = parse_thread_counts_response(&limited, "org", &bookmarks).unwrap_err();
        assert!(github::is_rate_limit_error(&err));
    }
}
