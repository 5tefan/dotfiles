//! Asynchronous GitHub CI status polling for `zed-pr-review stack --watch` and
//! automatic `.workspaces/<name>/scratch/CI_ISSUES.md` sync for isolated agents.
//!
//! All GitHub requests run on a dedicated background thread under
//! `github::with_background_deadlines`. Network outages, timeouts, missing `gh`
//! auth, rate limits, malformed responses, and local I/O failures are swallowed
//! so the interactive `jj l` TUI is never stalled or disrupted.

mod sync;

pub use sync::{
    FailingCheckReport, FilteredLog, WorkspaceInfo, extract_job_id_from_url, filter_job_logs,
    format_ci_issues_md, format_ci_passing_md, parse_workspace_list, resolve_workspace_dir,
    strip_iso8601_prefix, write_ci_issues_atomic,
};

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::github::{self, Client, PollBackoff};
use crate::jj::is_valid_sha;
use crate::model::PrLink;

use sync::{SyncFingerprint, list_remote_bookmark_commits, sync_all_workspaces};

const POLL_INTERVAL: Duration = Duration::from_secs(60);
const MAX_COMMITS_PER_QUERY: usize = 25;
const MAX_CACHE_ENTRIES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CiBadge {
    Passing,
    OptionalFailed,
    RequiredFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    Passing,
    Failing,
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckInfo {
    pub name: String,
    pub outcome: CheckOutcome,
    /// `Some(true)` = required, `Some(false)` = optional, `None` = unknown.
    pub is_required: Option<bool>,
    pub job_id: Option<u64>,
    pub details_url: Option<String>,
    pub timestamp: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitCiState {
    pub commit_sha: String,
    pub pr_number: Option<u64>,
    pub open_pr: Option<PrLink>,
    pub checks: Vec<CheckInfo>,
    pub badge: Option<CiBadge>,
}

pub enum CiRequest {
    UpdateCommits(Vec<String>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CiSnapshot {
    pub badges: HashMap<String, CiBadge>,
    pub pr_links: HashMap<String, PrLink>,
}

pub struct CiHandle {
    pub requests: mpsc::Sender<CiRequest>,
    pub replies: mpsc::Receiver<CiSnapshot>,
}

/// Spawn the dedicated background CI worker. Returns `None` only if thread
/// creation fails, allowing the TUI to proceed normally without CI indicators.
pub fn spawn_worker(root: &Path) -> Option<CiHandle> {
    let root = root.to_owned();
    let (requests, jobs) = mpsc::channel();
    let (results, replies) = mpsc::channel();
    std::thread::Builder::new()
        .name("ci-status".into())
        .spawn(move || run_worker(&root, jobs, results))
        .ok()?;
    Some(CiHandle { requests, replies })
}

struct WorkerState {
    client: Option<Client>,
    visible_commits: Vec<String>,
    last_polled_pushed: BTreeSet<String>,
    badge_cache: HashMap<String, CommitCiState>,
    pr_cache: HashMap<String, u64>,
    synced_workspaces: HashMap<String, SyncFingerprint>,
    last_sent: CiSnapshot,
    last_poll: Option<Instant>,
    backoff: PollBackoff,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            client: None,
            visible_commits: Vec::new(),
            last_polled_pushed: BTreeSet::new(),
            badge_cache: HashMap::new(),
            pr_cache: HashMap::new(),
            synced_workspaces: HashMap::new(),
            last_sent: CiSnapshot::default(),
            last_poll: None,
            backoff: PollBackoff::new(POLL_INTERVAL),
        }
    }
}

fn run_worker(root: &Path, jobs: mpsc::Receiver<CiRequest>, results: mpsc::Sender<CiSnapshot>) {
    let mut state = WorkerState::new();
    loop {
        let interval = state.backoff.interval();
        let timeout = match state.last_poll {
            None => interval,
            Some(last) => interval.saturating_sub(last.elapsed()),
        };
        let mut commits_updated = false;
        let mut timed_out = false;
        match jobs.recv_timeout(timeout) {
            Ok(CiRequest::UpdateCommits(commits)) => {
                if commits != state.visible_commits {
                    state.visible_commits = commits;
                    commits_updated = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        // Coalesce bursts of `jj l` refreshes into the latest visible commit list.
        while let Ok(CiRequest::UpdateCommits(commits)) = jobs.try_recv() {
            if commits != state.visible_commits {
                state.visible_commits = commits;
                commits_updated = true;
            }
        }

        if state.visible_commits.is_empty() {
            continue;
        }

        let due = state
            .last_poll
            .is_none_or(|last| last.elapsed() >= state.backoff.interval());
        if !commits_updated && !timed_out && !due {
            continue;
        }

        let remote_shas = match list_remote_bookmark_commits(root) {
            Ok(shas) => shas,
            Err(_) => continue,
        };
        let pushed_visible: BTreeSet<String> = state
            .visible_commits
            .iter()
            .filter(|sha| remote_shas.contains(*sha) && is_valid_sha(sha))
            .cloned()
            .collect();

        // Emit any already-cached badges immediately when visible commits change.
        if commits_updated && !send_visible_badges(&mut state, &pushed_visible, &results) {
            break;
        }

        let pushed_changed = pushed_visible != state.last_polled_pushed;
        if !due && !(pushed_changed && !state.backoff.is_backed_off()) {
            continue;
        }

        state.last_poll = Some(Instant::now());
        state.last_polled_pushed = pushed_visible.clone();

        if pushed_visible.is_empty() {
            if !send_visible_badges(&mut state, &pushed_visible, &results) {
                break;
            }
            continue;
        }

        if state.client.is_none() {
            match github::with_background_deadlines(|| Client::for_ci(root)) {
                Ok(client) => state.client = Some(client),
                Err(err) => {
                    state
                        .backoff
                        .record_failure(github::is_rate_limit_error(&err));
                    continue;
                }
            }
        }
        let Some(client) = state.client.clone() else {
            continue;
        };

        let shas: Vec<String> = pushed_visible.iter().cloned().collect();
        let fetched =
            github::with_background_deadlines(|| fetch_commits_ci(&client, &shas, &state.pr_cache));
        match fetched {
            Ok((states, remaining)) => {
                state.backoff.record_success(remaining);
                for ci_state in states {
                    if let Some(pr) = ci_state.pr_number {
                        state.pr_cache.insert(ci_state.commit_sha.clone(), pr);
                    }
                    state
                        .badge_cache
                        .insert(ci_state.commit_sha.clone(), ci_state);
                }
                if state.badge_cache.len() > MAX_CACHE_ENTRIES
                    || state.pr_cache.len() > MAX_CACHE_ENTRIES
                {
                    let visible_set: HashSet<&str> =
                        state.visible_commits.iter().map(String::as_str).collect();
                    state.badge_cache.retain(|sha, _| {
                        remote_shas.contains(sha) || visible_set.contains(sha.as_str())
                    });
                    state.pr_cache.retain(|sha, _| {
                        remote_shas.contains(sha) || visible_set.contains(sha.as_str())
                    });
                }
                if !send_visible_badges(&mut state, &pushed_visible, &results) {
                    break;
                }
                sync_all_workspaces(
                    root,
                    &client,
                    &remote_shas,
                    &state.badge_cache,
                    &mut state.synced_workspaces,
                );
            }
            Err(err) => {
                state
                    .backoff
                    .record_failure(github::is_rate_limit_error(&err));
            }
        }
    }
}

fn send_visible_badges(
    state: &mut WorkerState,
    pushed_visible: &BTreeSet<String>,
    results: &mpsc::Sender<CiSnapshot>,
) -> bool {
    let mut snapshot = CiSnapshot::default();
    for sha in pushed_visible {
        if let Some(ci) = state.badge_cache.get(sha.as_str()) {
            if let Some(badge) = ci.badge {
                snapshot.badges.insert(sha.clone(), badge);
            }
            if let Some(pr) = &ci.open_pr {
                snapshot.pr_links.insert(sha.clone(), pr.clone());
            }
        }
    }
    if snapshot != state.last_sent {
        state.last_sent = snapshot.clone();
        if results.send(snapshot).is_err() {
            return false;
        }
    }
    true
}

// ────────────────── Check Classification & Aggregation ──────────────────

pub fn classify_check_run(status: &str, conclusion: Option<&str>) -> CheckOutcome {
    if !status.eq_ignore_ascii_case("COMPLETED") {
        return CheckOutcome::Pending;
    }
    match conclusion.map(|c| c.to_ascii_uppercase()).as_deref() {
        Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => CheckOutcome::Passing,
        Some(_) => CheckOutcome::Failing,
        None => CheckOutcome::Pending,
    }
}

pub fn classify_status_context(state: &str) -> CheckOutcome {
    match state.to_ascii_uppercase().as_str() {
        "SUCCESS" => CheckOutcome::Passing,
        "FAILURE" | "ERROR" => CheckOutcome::Failing,
        _ => CheckOutcome::Pending,
    }
}

/// Aggregate check outcomes into a single TUI badge:
/// - Red `✗`: one or more required (or unknown-requiredness) checks are failing.
/// - Yellow `!`: no required checks are failing, and one or more optional checks are failing.
/// - Green `✓`: all checks are passing (none failing or pending).
/// - `None`: no checks exist, or checks are still running with no failures yet.
pub fn aggregate_badge(checks: &[CheckInfo]) -> Option<CiBadge> {
    if checks.is_empty() {
        return None;
    }
    let mut has_required_failure = false;
    let mut has_optional_failure = false;
    let mut has_pending = false;
    for check in checks {
        match check.outcome {
            CheckOutcome::Failing => {
                if check.is_required == Some(false) {
                    has_optional_failure = true;
                } else {
                    has_required_failure = true;
                }
            }
            CheckOutcome::Pending => has_pending = true,
            CheckOutcome::Passing => {}
        }
    }
    if has_required_failure {
        Some(CiBadge::RequiredFailed)
    } else if has_optional_failure {
        Some(CiBadge::OptionalFailed)
    } else if has_pending {
        None
    } else {
        Some(CiBadge::Passing)
    }
}

// ────────────────── GitHub GraphQL Polling ──────────────────

fn split_owner_repo(repo: &str) -> Result<(&str, &str)> {
    let mut parts = repo.split('/');
    let owner = parts.next().filter(|s| !s.is_empty());
    let name = parts.next().filter(|s| !s.is_empty());
    match (owner, name, parts.next()) {
        (Some(owner), Some(name), None) => Ok((owner, name)),
        _ => bail!("Invalid repository name: {repo}"),
    }
}

fn fetch_commits_ci(
    client: &Client,
    shas: &[String],
    pr_cache: &HashMap<String, u64>,
) -> Result<(Vec<CommitCiState>, Option<u64>)> {
    let (owner, name) = split_owner_repo(&client.repo)?;
    let mut all_states = Vec::new();
    let mut min_remaining: Option<u64> = None;

    for chunk in shas.chunks(MAX_COMMITS_PER_QUERY) {
        let query = build_rollup_query(chunk, pr_cache);
        let response = client.graphql(&query, &json!({ "owner": owner, "name": name }))?;
        let (rate_limited, remaining) = github::graphql_rate_limit_status(&response);
        if rate_limited {
            bail!("GitHub GraphQL API rate limit exceeded");
        }
        if let Some(rem) = remaining {
            min_remaining = Some(min_remaining.map_or(rem, |prev| prev.min(rem)));
        }
        let mut states = parse_rollup_response(&response, chunk)?;

        // For any failing commit where we just discovered a PR number and didn't
        // include `isRequired` in the first query, do a single follow-up batch.
        let need_required: Vec<(usize, String, u64)> = states
            .iter()
            .enumerate()
            .filter_map(|(idx, state)| {
                let pr = state.pr_number?;
                let has_unknown_failure = state
                    .checks
                    .iter()
                    .any(|c| c.outcome == CheckOutcome::Failing && c.is_required.is_none());
                has_unknown_failure.then(|| (idx, state.commit_sha.clone(), pr))
            })
            .collect();

        if !need_required.is_empty() {
            let req_query = build_required_query(&need_required);
            if let Ok(req_response) =
                client.graphql(&req_query, &json!({ "owner": owner, "name": name }))
            {
                apply_required_response(&req_response, &need_required, &mut states);
            }
        }

        all_states.extend(states);
    }

    Ok((all_states, min_remaining))
}

fn build_rollup_query(shas: &[String], pr_cache: &HashMap<String, u64>) -> String {
    let mut query = String::from(
        "query($owner: String!, $name: String!) { rateLimit { remaining } repository(owner: $owner, name: $name) {",
    );
    for (idx, sha) in shas.iter().enumerate() {
        let is_req_field = pr_cache
            .get(sha.as_str())
            .map(|pr| format!(" isRequired(pullRequestNumber: {pr})"))
            .unwrap_or_default();
        query.push_str(&format!(
            " c{idx}: object(oid: \"{sha}\") {{ ... on Commit {{ oid associatedPullRequests(first: 5) {{ nodes {{ number state headRefOid url }} }} statusCheckRollup {{ contexts(first: 100) {{ nodes {{ __typename ... on CheckRun {{ name status conclusion detailsUrl startedAt completedAt databaseId{is_req_field} }} ... on StatusContext {{ context state targetUrl createdAt{is_req_field} }} }} }} }} }} }}"
        ));
    }
    query.push_str(" } }");
    query
}

fn build_required_query(targets: &[(usize, String, u64)]) -> String {
    let mut query = String::from(
        "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) {",
    );
    for (q_idx, (_, sha, pr)) in targets.iter().enumerate() {
        query.push_str(&format!(
            " r{q_idx}: object(oid: \"{sha}\") {{ ... on Commit {{ statusCheckRollup {{ contexts(first: 100) {{ nodes {{ __typename ... on CheckRun {{ name isRequired(pullRequestNumber: {pr}) }} ... on StatusContext {{ context isRequired(pullRequestNumber: {pr}) }} }} }} }} }} }}"
        ));
    }
    query.push_str(" } }");
    query
}

pub fn parse_rollup_response(response: &Value, shas: &[String]) -> Result<Vec<CommitCiState>> {
    let repo = response
        .get("data")
        .and_then(|d| d.get("repository"))
        .and_then(Value::as_object)
        .context("Missing repository in GraphQL response")?;

    let mut results = Vec::with_capacity(shas.len());
    for (idx, sha) in shas.iter().enumerate() {
        let alias = format!("c{idx}");
        let Some(commit) = repo.get(&alias).and_then(Value::as_object) else {
            continue;
        };
        let (pr_number, open_pr) = select_associated_pr(commit.get("associatedPullRequests"), sha);
        let checks = parse_contexts(commit.get("statusCheckRollup"));
        let badge = aggregate_badge(&checks);
        results.push(CommitCiState {
            commit_sha: sha.clone(),
            pr_number,
            open_pr,
            checks,
            badge,
        });
    }
    Ok(results)
}

fn select_associated_pr(associated: Option<&Value>, sha: &str) -> (Option<u64>, Option<PrLink>) {
    let Some(nodes) = associated
        .and_then(|value| value.get("nodes"))
        .and_then(Value::as_array)
    else {
        return (None, None);
    };
    let mut open_match: Option<(u64, Option<String>)> = None;
    let mut any_open: Option<(u64, Option<String>)> = None;
    let mut first = None;
    for node in nodes {
        let Some(number) = node.get("number").and_then(Value::as_u64) else {
            continue;
        };
        if first.is_none() {
            first = Some(number);
        }
        let is_open = node
            .get("state")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("OPEN"));
        if is_open {
            let url = node
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| crate::log_data::is_valid_pr_url(url))
                .map(str::to_owned);
            if any_open.is_none() {
                any_open = Some((number, url.clone()));
            }
            if node
                .get("headRefOid")
                .and_then(Value::as_str)
                .is_some_and(|oid| oid.eq_ignore_ascii_case(sha))
            {
                open_match = Some((number, url));
            }
        }
    }
    let chosen_open = open_match.or(any_open);
    let pr_number = chosen_open.as_ref().map(|(number, _)| *number).or(first);
    let open_pr = chosen_open.and_then(|(number, url)| url.map(|url| PrLink { number, url }));
    (pr_number, open_pr)
}

fn parse_contexts(rollup: Option<&Value>) -> Vec<CheckInfo> {
    let Some(nodes) = rollup
        .and_then(|r| r.get("contexts"))
        .and_then(|c| c.get("nodes"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let mut checks = Vec::new();
    for node in nodes {
        let Some(typename) = node.get("__typename").and_then(Value::as_str) else {
            continue;
        };
        match typename {
            "CheckRun" => {
                let Some(name) = node.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let status = node.get("status").and_then(Value::as_str).unwrap_or("");
                let conclusion = node.get("conclusion").and_then(Value::as_str);
                let details_url = node
                    .get("detailsUrl")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let job_id = node
                    .get("databaseId")
                    .and_then(Value::as_u64)
                    .or_else(|| details_url.as_deref().and_then(extract_job_id_from_url));
                let timestamp = node
                    .get("completedAt")
                    .and_then(Value::as_str)
                    .or_else(|| node.get("startedAt").and_then(Value::as_str))
                    .map(str::to_owned);
                let is_required = node.get("isRequired").and_then(Value::as_bool);
                checks.push(CheckInfo {
                    name: name.to_owned(),
                    outcome: classify_check_run(status, conclusion),
                    is_required,
                    job_id,
                    details_url,
                    timestamp,
                });
            }
            "StatusContext" => {
                let Some(context) = node.get("context").and_then(Value::as_str) else {
                    continue;
                };
                let state = node.get("state").and_then(Value::as_str).unwrap_or("");
                let details_url = node
                    .get("targetUrl")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let job_id = details_url.as_deref().and_then(extract_job_id_from_url);
                let timestamp = node
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let is_required = node.get("isRequired").and_then(Value::as_bool);
                checks.push(CheckInfo {
                    name: context.to_owned(),
                    outcome: classify_status_context(state),
                    is_required,
                    job_id,
                    details_url,
                    timestamp,
                });
            }
            _ => {}
        }
    }
    checks
}

pub fn apply_required_response(
    response: &Value,
    targets: &[(usize, String, u64)],
    states: &mut [CommitCiState],
) {
    let Some(repo) = response
        .get("data")
        .and_then(|d| d.get("repository"))
        .and_then(Value::as_object)
    else {
        return;
    };
    for (q_idx, (state_idx, _, _)) in targets.iter().enumerate() {
        let alias = format!("r{q_idx}");
        let Some(nodes) = repo
            .get(&alias)
            .and_then(|c| c.get("statusCheckRollup"))
            .and_then(|r| r.get("contexts"))
            .and_then(|c| c.get("nodes"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        let mut required_map: HashMap<&str, bool> = HashMap::new();
        for node in nodes {
            let name = node
                .get("name")
                .or_else(|| node.get("context"))
                .and_then(Value::as_str);
            let req = node.get("isRequired").and_then(Value::as_bool);
            if let (Some(name), Some(req)) = (name, req) {
                required_map
                    .entry(name)
                    .and_modify(|v| *v |= req)
                    .or_insert(req);
            }
        }
        if let Some(state) = states.get_mut(*state_idx) {
            for check in &mut state.checks {
                if let Some(&req) = required_map.get(check.name.as_str()) {
                    check.is_required = Some(req);
                }
            }
            state.badge = aggregate_badge(&state.checks);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(name: &str, outcome: CheckOutcome, is_required: Option<bool>) -> CheckInfo {
        CheckInfo {
            name: name.to_owned(),
            outcome,
            is_required,
            job_id: None,
            details_url: None,
            timestamp: None,
        }
    }

    #[test]
    fn aggregate_badge_handles_required_optional_passing_pending_and_empty() {
        assert_eq!(aggregate_badge(&[]), None);

        // All passing -> green ✓
        assert_eq!(
            aggregate_badge(&[
                check("build", CheckOutcome::Passing, Some(true)),
                check("lint", CheckOutcome::Passing, Some(false)),
            ]),
            Some(CiBadge::Passing)
        );

        // Required failing -> red ✗ (even if optional also passes or fails)
        assert_eq!(
            aggregate_badge(&[
                check("build", CheckOutcome::Failing, Some(true)),
                check("lint", CheckOutcome::Passing, Some(false)),
            ]),
            Some(CiBadge::RequiredFailed)
        );
        assert_eq!(
            aggregate_badge(&[
                check("build", CheckOutcome::Failing, Some(true)),
                check("lint", CheckOutcome::Failing, Some(false)),
            ]),
            Some(CiBadge::RequiredFailed)
        );

        // All required passing + optional failing -> yellow !
        assert_eq!(
            aggregate_badge(&[
                check("build", CheckOutcome::Passing, Some(true)),
                check("lint", CheckOutcome::Failing, Some(false)),
            ]),
            Some(CiBadge::OptionalFailed)
        );

        // Unknown requiredness failing -> falls back to red ✗
        assert_eq!(
            aggregate_badge(&[
                check("build", CheckOutcome::Failing, None),
                check("lint", CheckOutcome::Passing, Some(false)),
            ]),
            Some(CiBadge::RequiredFailed)
        );

        // Pending with no failures -> nothing
        assert_eq!(
            aggregate_badge(&[
                check("build", CheckOutcome::Passing, Some(true)),
                check("test", CheckOutcome::Pending, Some(true)),
            ]),
            None
        );

        // Pending required + failing optional -> yellow !
        assert_eq!(
            aggregate_badge(&[
                check("build", CheckOutcome::Pending, Some(true)),
                check("lint", CheckOutcome::Failing, Some(false)),
            ]),
            Some(CiBadge::OptionalFailed)
        );
    }

    #[test]
    fn fault_isolation_on_malformed_or_error_graphql_responses() {
        let sha = "a".repeat(40);
        // API error / missing data yields Err (silently ignored by worker -> no badge)
        let err_resp = json!({ "errors": [{ "message": "API rate limit exceeded" }] });
        assert!(parse_rollup_response(&err_resp, std::slice::from_ref(&sha)).is_err());

        // Null commit object (unpushed / unknown SHA) yields empty list -> no badge
        let null_resp = json!({ "data": { "repository": { "c0": null } } });
        let parsed = parse_rollup_response(&null_resp, std::slice::from_ref(&sha)).unwrap();
        assert!(parsed.is_empty());

        // Empty rollup yields None badge
        let empty_resp = json!({
            "data": {
                "repository": {
                    "c0": {
                        "oid": sha,
                        "associatedPullRequests": { "nodes": [] },
                        "statusCheckRollup": null
                    }
                }
            }
        });
        let parsed = parse_rollup_response(&empty_resp, std::slice::from_ref(&sha)).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].badge, None);
    }

    #[test]
    fn rollup_parsing_and_required_overlay() {
        let sha = "b".repeat(40);
        let resp = json!({
            "data": {
                "repository": {
                    "c0": {
                        "oid": sha,
                        "associatedPullRequests": {
                            "nodes": [{
                                "number": 42,
                                "state": "OPEN",
                                "headRefOid": sha,
                                "url": "https://github.com/o/r/pull/42"
                            }]
                        },
                        "statusCheckRollup": {
                            "contexts": {
                                "nodes": [
                                    {
                                        "__typename": "CheckRun",
                                        "name": "required-test",
                                        "status": "COMPLETED",
                                        "conclusion": "SUCCESS",
                                        "detailsUrl": "https://github.com/o/r/actions/runs/1/job/111",
                                        "completedAt": "2026-11-25T10:00:00Z",
                                        "databaseId": 111
                                    },
                                    {
                                        "__typename": "CheckRun",
                                        "name": "optional-lint",
                                        "status": "COMPLETED",
                                        "conclusion": "FAILURE",
                                        "detailsUrl": "https://github.com/o/r/actions/runs/1/job/222",
                                        "completedAt": "2026-11-25T10:01:00Z",
                                        "databaseId": 222
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        });
        let mut states = parse_rollup_response(&resp, std::slice::from_ref(&sha)).unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].pr_number, Some(42));
        assert_eq!(
            states[0].open_pr,
            Some(PrLink {
                number: 42,
                url: "https://github.com/o/r/pull/42".into(),
            })
        );
        // Before requiredness overlay, unknown requiredness falls back to RequiredFailed.
        assert_eq!(states[0].badge, Some(CiBadge::RequiredFailed));

        let req_resp = json!({
            "data": {
                "repository": {
                    "r0": {
                        "statusCheckRollup": {
                            "contexts": {
                                "nodes": [
                                    { "__typename": "CheckRun", "name": "required-test", "isRequired": true },
                                    { "__typename": "CheckRun", "name": "optional-lint", "isRequired": false }
                                ]
                            }
                        }
                    }
                }
            }
        });
        apply_required_response(&req_resp, &[(0, sha.clone(), 42)], &mut states);
        assert_eq!(states[0].badge, Some(CiBadge::OptionalFailed));
    }
}
