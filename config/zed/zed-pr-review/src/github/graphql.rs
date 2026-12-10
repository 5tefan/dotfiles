//! GitHub GraphQL queries, mutations, and review-thread pagination.

use super::Client;
use super::parse::{required_string, validate_path, validate_sha};
use crate::model::{ReviewSummary, ReviewThread, ThreadComment};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashSet;

const MAX_GRAPHQL_PAGES: usize = 500;

const MARK_PR_READY_MUTATION: &str = "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { pullRequest { id isDraft } } }";

const OPEN_PRS_QUERY: &str = r#"query($owner: String!, $name: String!, $cursor: String) {
  viewer {
    login
  }
  repository(owner: $owner, name: $name) {
    pullRequests(
      states: OPEN
      first: 100
      after: $cursor
      orderBy: {field: CREATED_AT, direction: ASC}
    ) {
      pageInfo {
        hasNextPage
        endCursor
      }
      nodes {
        number
        url
        title
        isDraft
        author {
          login
        }
        headRefName
        headRefOid
        headRepository {
          nameWithOwner
        }
        baseRefName
        baseRefOid
      }
    }
  }
}"#;

const REVIEW_THREADS_QUERY: &str = r#"query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      headRefOid
      reviews(first: 100) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          author { login }
          state
          body
          submittedAt
          url
        }
      }
      reviewThreads(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          isResolved
          isOutdated
          isCollapsed
          path
          line
          originalLine
          startLine
          diffSide
          comments(first: 100) {
            pageInfo { hasNextPage endCursor }
            nodes {
              id
              databaseId
              author { login }
              body
              createdAt
              url
            }
          }
        }
      }
    }
  }
}"#;

const REVIEW_SUMMARIES_QUERY: &str = r#"query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviews(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          author { login }
          state
          body
          submittedAt
          url
        }
      }
    }
  }
}"#;

const REVIEW_THREAD_BY_ID_QUERY: &str = r#"query($id: ID!) {
  node(id: $id) {
    ... on PullRequestReviewThread {
      id
      isResolved
      isOutdated
      isCollapsed
      path
      line
      originalLine
      startLine
      diffSide
      comments(first: 100) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          databaseId
          author { login }
          body
          createdAt
          url
        }
      }
    }
  }
}"#;

const REVIEW_THREAD_COMMENTS_QUERY: &str = r#"query($id: ID!, $after: String) {
  node(id: $id) {
    ... on PullRequestReviewThread {
      comments(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          databaseId
          author { login }
          body
          createdAt
          url
        }
      }
    }
  }
}"#;

const REPLY_TO_REVIEW_THREAD_MUTATION: &str = r#"mutation($threadId: ID!, $body: String!) {
  addPullRequestReviewThreadReply(input: {pullRequestReviewThreadId: $threadId, body: $body}) {
    comment {
      id
      databaseId
      author { login }
      body
      createdAt
      url
    }
  }
}"#;

const RESOLVE_REVIEW_THREAD_MUTATION: &str = r#"mutation($threadId: ID!) {
  resolveReviewThread(input: {threadId: $threadId}) {
    thread {
      id
      isResolved
    }
  }
}"#;

#[derive(Debug)]
pub(crate) struct ReviewThreadsPage {
    pub threads: Vec<(ReviewThread, Option<String>)>,
    pub has_next_page: bool,
    pub end_cursor: Option<String>,
    pub reviews: Vec<ReviewSummary>,
    pub reviews_next_cursor: Option<String>,
}

struct ReviewSummariesPage {
    reviews: Vec<ReviewSummary>,
    has_next_page: bool,
    end_cursor: Option<String>,
}

struct ThreadCommentsPage {
    comments: Vec<ThreadComment>,
    has_next_page: bool,
    end_cursor: Option<String>,
}

struct OpenPrsPage {
    viewer: String,
    prs: Vec<Value>,
    has_next_page: bool,
    end_cursor: Option<String>,
}

impl Client {
    /// Fetch the authenticated viewer login and all open PRs in the repository via
    /// GitHub's GraphQL API, converting each node into the REST PR JSON shape expected
    /// by `Stack::from_listing`.
    pub fn list_open_prs_graphql(&self) -> Result<(String, Vec<Value>)> {
        self.validate_target()?;
        let (owner, name) = self
            .repo
            .split_once('/')
            .context("Repository must be OWNER/REPO")?;
        let mut viewer: Option<String> = None;
        let mut values = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for _ in 0..MAX_GRAPHQL_PAGES {
            let response = self.graphql(
                OPEN_PRS_QUERY,
                &json!({
                    "owner": owner,
                    "name": name,
                    "cursor": cursor,
                }),
            )?;
            let page = parse_open_prs_page(&response, &self.repo)?;
            if let Some(expected_viewer) = &viewer {
                ensure!(
                    expected_viewer == &page.viewer,
                    "The authenticated viewer changed during paginated stack discovery"
                );
            } else {
                viewer = Some(page.viewer);
            }
            values.extend(page.prs);
            if !page.has_next_page {
                return Ok((viewer.unwrap_or_default(), values));
            }
            let next = page
                .end_cursor
                .context("pullRequests pageInfo missing endCursor")?;
            ensure!(
                seen_cursors.insert(next.clone()),
                "GitHub GraphQL pullRequests pagination repeated cursor"
            );
            cursor = Some(next);
        }
        bail!("GitHub GraphQL pullRequests pagination exceeded {MAX_GRAPHQL_PAGES}-page limit")
    }

    /// Mark a draft pull request ready for review via GitHub's GraphQL API.
    pub fn mark_pr_ready(&self, node_id: &str) -> Result<()> {
        self.validate_target()?;
        ensure!(
            !node_id.trim().is_empty(),
            "PR response has an empty node_id"
        );
        let response = self.graphql(MARK_PR_READY_MUTATION, &json!({ "id": node_id }))?;
        check_graphql_errors(&response)?;
        let pr = &response["data"]["markPullRequestReadyForReview"]["pullRequest"];
        ensure!(
            pr["id"] == node_id && pr["isDraft"] == false,
            "Unexpected mark-ready response; outcome is uncertain, check GitHub before retrying"
        );
        Ok(())
    }

    /// Fetch all review threads for a pull request via GitHub's GraphQL API.
    /// Paginates both threads and per-thread comments.
    pub fn fetch_review_threads(
        &self,
        pr_number: u64,
        bookmark: &str,
        head_sha: &str,
    ) -> Result<Vec<ReviewThread>> {
        Ok(self.fetch_review_feedback(pr_number, bookmark, head_sha)?.1)
    }

    /// Fetch both review summaries and review threads for a pull request via GitHub's GraphQL API.
    /// Paginates threads, per-thread comments, and reviews.
    pub fn fetch_review_feedback(
        &self,
        pr_number: u64,
        bookmark: &str,
        head_sha: &str,
    ) -> Result<(Vec<ReviewSummary>, Vec<ReviewThread>)> {
        self.validate_target()?;
        ensure!(pr_number > 0, "PR number must be greater than 0");
        let (owner, name) = self
            .repo
            .split_once('/')
            .context("Repository must be OWNER/REPO")?;
        let mut reviews = Vec::new();
        let mut threads = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for page_index in 0..MAX_GRAPHQL_PAGES {
            let response = self.graphql(
                REVIEW_THREADS_QUERY,
                &json!({
                    "owner": owner,
                    "name": name,
                    "number": pr_number,
                    "after": cursor,
                }),
            )?;
            let page = parse_review_threads_page(&response, pr_number, bookmark, head_sha)?;
            if page_index == 0 {
                reviews.extend(page.reviews);
                self.paginate_review_summaries(
                    owner,
                    name,
                    pr_number,
                    &mut reviews,
                    page.reviews_next_cursor,
                )?;
            }
            for (mut thread, comments_cursor) in page.threads {
                self.paginate_thread_comments(&mut thread, comments_cursor)?;
                threads.push(thread);
            }
            if !page.has_next_page {
                return Ok((reviews, threads));
            }
            let next = page
                .end_cursor
                .context("reviewThreads pageInfo missing endCursor")?;
            ensure!(
                seen_cursors.insert(next.clone()),
                "GitHub GraphQL reviewThreads pagination repeated cursor"
            );
            cursor = Some(next);
        }
        bail!("GitHub GraphQL reviewThreads pagination exceeded {MAX_GRAPHQL_PAGES}-page limit")
    }

    fn paginate_review_summaries(
        &self,
        owner: &str,
        name: &str,
        pr_number: u64,
        reviews: &mut Vec<ReviewSummary>,
        initial_cursor: Option<String>,
    ) -> Result<()> {
        let Some(mut cursor) = initial_cursor else {
            return Ok(());
        };
        let mut seen_cursors = HashSet::new();
        seen_cursors.insert(cursor.clone());
        for _ in 0..MAX_GRAPHQL_PAGES {
            let response = self.graphql(
                REVIEW_SUMMARIES_QUERY,
                &json!({
                    "owner": owner,
                    "name": name,
                    "number": pr_number,
                    "after": cursor,
                }),
            )?;
            check_graphql_errors(&response)?;
            let container = response
                .get("data")
                .and_then(|d| d.get("repository"))
                .and_then(|r| r.get("pullRequest"))
                .and_then(|p| p.get("reviews"))
                .context("Missing reviews in GraphQL response")?;
            let page = parse_review_summaries(container)?;
            reviews.extend(page.reviews);
            if !page.has_next_page {
                return Ok(());
            }
            let next = page
                .end_cursor
                .context("reviews pageInfo missing endCursor")?;
            ensure!(
                seen_cursors.insert(next.clone()),
                "GitHub GraphQL reviews pagination repeated cursor"
            );
            cursor = next;
        }
        bail!("GitHub GraphQL reviews pagination exceeded {MAX_GRAPHQL_PAGES}-page limit")
    }

    /// Re-fetch a single review thread by its GraphQL node ID.
    pub fn fetch_review_thread(
        &self,
        thread_id: &str,
        pr_number: u64,
        bookmark: &str,
        head_sha: &str,
    ) -> Result<ReviewThread> {
        self.validate_target()?;
        ensure!(
            !thread_id.trim().is_empty(),
            "Review thread ID must not be empty"
        );
        let response = self.graphql(REVIEW_THREAD_BY_ID_QUERY, &json!({ "id": thread_id }))?;
        check_graphql_errors(&response)?;
        let node = response
            .get("data")
            .and_then(|d| d.get("node"))
            .filter(|n| !n.is_null())
            .context("Review thread not found on GitHub")?;
        let (mut thread, comments_cursor) =
            parse_review_thread_node(node, pr_number, bookmark, head_sha)?;
        self.paginate_thread_comments(&mut thread, comments_cursor)?;
        Ok(thread)
    }

    fn paginate_thread_comments(
        &self,
        thread: &mut ReviewThread,
        initial_cursor: Option<String>,
    ) -> Result<()> {
        let Some(mut next_cursor) = initial_cursor else {
            return Ok(());
        };
        let mut seen_cursors = HashSet::new();
        for _ in 0..MAX_GRAPHQL_PAGES {
            ensure!(
                seen_cursors.insert(next_cursor.clone()),
                "GitHub GraphQL thread comments pagination repeated cursor"
            );
            let more = self.fetch_thread_comments_page(&thread.id, &next_cursor)?;
            thread.comments.extend(more.comments);
            if !more.has_next_page {
                return Ok(());
            }
            next_cursor = more.end_cursor.context(
                "Review thread comments pageInfo has hasNextPage=true but missing endCursor",
            )?;
        }
        bail!("GitHub GraphQL thread comments pagination exceeded {MAX_GRAPHQL_PAGES}-page limit")
    }

    fn fetch_thread_comments_page(
        &self,
        thread_id: &str,
        after: &str,
    ) -> Result<ThreadCommentsPage> {
        let response = self.graphql(
            REVIEW_THREAD_COMMENTS_QUERY,
            &json!({ "id": thread_id, "after": after }),
        )?;
        check_graphql_errors(&response)?;
        let comments = response
            .get("data")
            .and_then(|d| d.get("node"))
            .and_then(|n| n.get("comments"))
            .context("Missing comments in thread comments GraphQL response")?;
        parse_thread_comments(comments)
    }

    /// Post a reply to a pull request review thread via GraphQL.
    pub fn reply_to_review_thread(&self, thread_id: &str, body: &str) -> Result<ThreadComment> {
        self.validate_target()?;
        ensure!(
            !thread_id.trim().is_empty(),
            "Review thread ID must not be empty"
        );
        ensure!(!body.trim().is_empty(), "Reply body must not be empty");
        let response = self.graphql(
            REPLY_TO_REVIEW_THREAD_MUTATION,
            &json!({
                "threadId": thread_id,
                "body": body,
            }),
        )?;
        check_graphql_errors(&response)?;
        let comment = response
            .get("data")
            .and_then(|d| d.get("addPullRequestReviewThreadReply"))
            .and_then(|r| r.get("comment"))
            .filter(|c| !c.is_null())
            .context("Unexpected addPullRequestReviewThreadReply response; outcome is uncertain")?;
        parse_thread_comment(comment)
    }

    /// Resolve a pull request review thread via GraphQL.
    pub fn resolve_review_thread(&self, thread_id: &str) -> Result<bool> {
        self.validate_target()?;
        ensure!(
            !thread_id.trim().is_empty(),
            "Review thread ID must not be empty"
        );
        let response = self.graphql(
            RESOLVE_REVIEW_THREAD_MUTATION,
            &json!({ "threadId": thread_id }),
        )?;
        check_graphql_errors(&response)?;
        let thread = response
            .get("data")
            .and_then(|d| d.get("resolveReviewThread"))
            .and_then(|r| r.get("thread"))
            .filter(|t| !t.is_null())
            .context("Unexpected resolveReviewThread response; outcome is uncertain")?;
        let returned_id = required_string(thread, "id")?;
        ensure!(
            returned_id == thread_id,
            "resolveReviewThread returned mismatched thread ID"
        );
        thread["isResolved"]
            .as_bool()
            .context("resolveReviewThread response missing boolean isResolved")
    }
}

pub(super) fn check_graphql_errors(response: &Value) -> Result<()> {
    if let Some(errors) = response.get("errors").and_then(Value::as_array)
        && !errors.is_empty()
    {
        let messages: Vec<String> = errors
            .iter()
            .filter_map(|e| {
                let kind = e.get("type").and_then(Value::as_str);
                let msg = e.get("message").and_then(Value::as_str);
                match (kind, msg) {
                    (Some(kind), Some(msg)) => Some(format!("{kind}: {msg}")),
                    (Some(kind), None) => Some(kind.to_owned()),
                    (None, Some(msg)) => Some(msg.to_owned()),
                    (None, None) => None,
                }
            })
            .collect();
        let detail = if messages.is_empty() {
            "unknown GraphQL error".to_owned()
        } else {
            messages.join("; ")
        };
        bail!("GitHub GraphQL error: {detail}");
    }
    Ok(())
}

fn parse_open_prs_page(response: &Value, repo: &str) -> Result<OpenPrsPage> {
    check_graphql_errors(response)?;
    let data = response
        .get("data")
        .filter(|value| value.is_object())
        .context("GitHub GraphQL response is missing data")?;
    let viewer = required_string(&data["viewer"], "login")?.trim().to_owned();
    ensure!(!viewer.is_empty(), "GitHub GraphQL viewer login is empty");
    let pull_requests = data
        .get("repository")
        .and_then(|value| value.get("pullRequests"))
        .filter(|value| value.is_object())
        .context("GitHub GraphQL response is missing repository.pullRequests")?;
    let page_info = pull_requests
        .get("pageInfo")
        .filter(|value| value.is_object())
        .context("pullRequests response is missing pageInfo")?;
    let has_next_page = page_info
        .get("hasNextPage")
        .and_then(Value::as_bool)
        .context("pullRequests pageInfo missing boolean hasNextPage")?;
    let end_cursor = page_info
        .get("endCursor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let nodes = pull_requests
        .get("nodes")
        .and_then(Value::as_array)
        .context("pullRequests response is missing nodes array")?;
    let mut prs = Vec::with_capacity(nodes.len());
    for node in nodes {
        ensure!(
            node.is_object(),
            "pullRequests nodes contains a non-object entry"
        );
        let head_repo = match node.get("headRepository") {
            Some(Value::Null) | None => Value::Null,
            Some(head_repo_obj) => json!({
                "full_name": head_repo_obj.get("nameWithOwner").cloned().unwrap_or(Value::Null),
            }),
        };
        let author_login = node
            .get("author")
            .and_then(|author| author.get("login"))
            .cloned()
            .unwrap_or(Value::Null);
        prs.push(json!({
            "number": node.get("number").cloned().unwrap_or(Value::Null),
            "state": "open",
            "merged": false,
            "merged_at": Value::Null,
            "html_url": node.get("url").cloned().unwrap_or(Value::Null),
            "title": node.get("title").cloned().unwrap_or(Value::Null),
            "draft": node.get("isDraft").cloned().unwrap_or(Value::Null),
            "user": {
                "login": author_login,
            },
            "head": {
                "ref": node.get("headRefName").cloned().unwrap_or(Value::Null),
                "sha": node.get("headRefOid").cloned().unwrap_or(Value::Null),
                "repo": head_repo,
            },
            "base": {
                "ref": node.get("baseRefName").cloned().unwrap_or(Value::Null),
                "sha": node.get("baseRefOid").cloned().unwrap_or(Value::Null),
                "repo": {
                    "full_name": repo,
                },
            },
        }));
    }
    Ok(OpenPrsPage {
        viewer,
        prs,
        has_next_page,
        end_cursor,
    })
}

pub(crate) fn parse_review_threads_page(
    response: &Value,
    pr_number: u64,
    bookmark: &str,
    head_sha: &str,
) -> Result<ReviewThreadsPage> {
    check_graphql_errors(response)?;
    let pr = response
        .get("data")
        .and_then(|d| d.get("repository"))
        .and_then(|r| r.get("pullRequest"))
        .filter(|p| !p.is_null())
        .with_context(|| format!("PR #{pr_number} not found in GraphQL response"))?;
    let resolved_head_sha = match pr
        .get("headRefOid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(oid) => {
            validate_sha(oid)?;
            oid
        }
        None => head_sha,
    };
    let container = pr
        .get("reviewThreads")
        .context("Missing reviewThreads in GraphQL response")?;
    let has_next_page = container
        .get("pageInfo")
        .and_then(|p| p.get("hasNextPage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let end_cursor = container
        .get("pageInfo")
        .and_then(|p| p.get("endCursor"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let nodes = container
        .get("nodes")
        .and_then(Value::as_array)
        .context("reviewThreads.nodes is not an array")?;
    let mut threads = Vec::with_capacity(nodes.len());
    for node in nodes {
        if node.is_null() {
            continue;
        }
        threads.push(parse_review_thread_node(
            node,
            pr_number,
            bookmark,
            resolved_head_sha,
        )?);
    }
    let (reviews, reviews_next_cursor) = match pr.get("reviews").filter(|v| !v.is_null()) {
        Some(container) => {
            let page = parse_review_summaries(container)?;
            let next = if page.has_next_page {
                let cursor = page
                    .end_cursor
                    .context("reviews pageInfo has hasNextPage=true but missing endCursor")?;
                Some(cursor)
            } else {
                None
            };
            (page.reviews, next)
        }
        None => (Vec::new(), None),
    };
    Ok(ReviewThreadsPage {
        threads,
        has_next_page,
        end_cursor,
        reviews,
        reviews_next_cursor,
    })
}

fn parse_review_summaries(value: &Value) -> Result<ReviewSummariesPage> {
    let has_next_page = value
        .get("pageInfo")
        .and_then(|p| p.get("hasNextPage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let end_cursor = value
        .get("pageInfo")
        .and_then(|p| p.get("endCursor"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let nodes = value
        .get("nodes")
        .and_then(Value::as_array)
        .context("reviews.nodes is not an array")?;
    let mut reviews = Vec::new();
    for node in nodes {
        if node.is_null() {
            continue;
        }
        let body = node
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if body.trim().is_empty() {
            continue;
        }
        let id = node
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let author = node
            .get("author")
            .and_then(|a| a.get("login"))
            .and_then(Value::as_str)
            .unwrap_or("ghost")
            .to_owned();
        let state = node
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let submitted_at = node
            .get("submittedAt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let url = node
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        reviews.push(ReviewSummary {
            id,
            author,
            state,
            body,
            submitted_at,
            url,
        });
    }
    Ok(ReviewSummariesPage {
        reviews,
        has_next_page,
        end_cursor,
    })
}

pub(crate) fn parse_review_thread_node(
    node: &Value,
    pr_number: u64,
    bookmark: &str,
    head_sha: &str,
) -> Result<(ReviewThread, Option<String>)> {
    let id = required_string(node, "id")?.to_owned();
    ensure!(!id.trim().is_empty(), "Review thread has an empty id");
    let is_resolved = node["isResolved"]
        .as_bool()
        .context("Review thread missing boolean isResolved")?;
    let is_outdated = node["isOutdated"].as_bool().unwrap_or(false);
    let is_collapsed = node["isCollapsed"].as_bool().unwrap_or(false);
    let path = required_string(node, "path")?;
    validate_path(path)?;
    let path = path.to_owned();
    let line = node["line"].as_u64().and_then(|v| u32::try_from(v).ok());
    let original_line = node["originalLine"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok());
    let start_line = node["startLine"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok());
    let diff_side = node["diffSide"].as_str().unwrap_or("RIGHT").to_owned();
    let comments_val = node
        .get("comments")
        .context("Review thread missing comments")?;
    let comments_page = parse_thread_comments(comments_val)?;
    let next_cursor = if comments_page.has_next_page {
        let cursor = comments_page.end_cursor.context(
            "Review thread comments pageInfo has hasNextPage=true but missing endCursor",
        )?;
        Some(cursor)
    } else {
        None
    };
    Ok((
        ReviewThread {
            id,
            is_resolved,
            is_outdated,
            is_collapsed,
            path,
            line,
            original_line,
            start_line,
            diff_side,
            comments: comments_page.comments,
            pr_number,
            bookmark: bookmark.to_owned(),
            head_sha: head_sha.to_owned(),
        },
        next_cursor,
    ))
}

fn parse_thread_comments(value: &Value) -> Result<ThreadCommentsPage> {
    let has_next_page = value
        .get("pageInfo")
        .and_then(|p| p.get("hasNextPage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let end_cursor = value
        .get("pageInfo")
        .and_then(|p| p.get("endCursor"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let nodes = value
        .get("nodes")
        .and_then(Value::as_array)
        .context("comments.nodes is not an array")?;
    let mut comments = Vec::with_capacity(nodes.len());
    for node in nodes {
        if node.is_null() {
            continue;
        }
        comments.push(parse_thread_comment(node)?);
    }
    Ok(ThreadCommentsPage {
        comments,
        has_next_page,
        end_cursor,
    })
}

fn parse_thread_comment(node: &Value) -> Result<ThreadComment> {
    let id = required_string(node, "id")?.to_owned();
    ensure!(!id.trim().is_empty(), "Thread comment has an empty id");
    let database_id = node.get("databaseId").and_then(Value::as_u64);
    let author = node
        .get("author")
        .and_then(|a| a.get("login"))
        .and_then(Value::as_str)
        .unwrap_or("ghost")
        .to_owned();
    let body = node
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let created_at = node
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let url = node
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok(ThreadComment {
        id,
        database_id,
        author,
        body,
        created_at,
        url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::is_rate_limit_error;
    use serde_json::json;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn parses_review_threads_graphql_page_and_rejects_errors() {
        let response = json!({
            "data": {
                "repository": {
                    "pullRequest": {
                        "headRefOid": HEAD,
                        "reviewThreads": {
                            "pageInfo": { "hasNextPage": true, "endCursor": "CUR1" },
                            "nodes": [
                                {
                                    "id": "PRRT_1",
                                    "isResolved": false,
                                    "isOutdated": true,
                                    "isCollapsed": false,
                                    "path": "src/lib.rs",
                                    "line": null,
                                    "originalLine": 42,
                                    "startLine": null,
                                    "diffSide": "RIGHT",
                                    "comments": {
                                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                                        "nodes": [
                                            {
                                                "id": "PRRC_1",
                                                "databaseId": 1001,
                                                "author": { "login": "alice" },
                                                "body": "Please rename this.",
                                                "createdAt": "2026-01-01T00:00:00Z",
                                                "url": "https://github.com/org/project/pull/42#discussion_r1001"
                                            },
                                            {
                                                "id": "PRRC_2",
                                                "databaseId": null,
                                                "author": null,
                                                "body": "Follow-up",
                                                "createdAt": "2026-01-02T00:00:00Z",
                                                "url": ""
                                            }
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });
        let page = parse_review_threads_page(&response, 42, "feat-a", "").unwrap();
        assert!(page.has_next_page);
        assert_eq!(page.end_cursor.as_deref(), Some("CUR1"));
        assert_eq!(page.threads.len(), 1);
        let (thread, next_comment_cursor) = &page.threads[0];
        assert!(next_comment_cursor.is_none());
        assert_eq!(thread.id, "PRRT_1");
        assert!(!thread.is_resolved);
        assert!(thread.is_outdated);
        assert_eq!(thread.path, "src/lib.rs");
        assert_eq!(thread.line, None);
        assert_eq!(thread.original_line, Some(42));
        assert_eq!(thread.effective_line(), Some(42));
        assert_eq!(thread.head_sha, HEAD);
        assert_eq!(thread.bookmark, "feat-a");
        assert_eq!(thread.comments.len(), 2);
        assert_eq!(thread.comments[0].author, "alice");
        assert_eq!(thread.comments[0].database_id, Some(1001));
        assert_eq!(thread.comments[1].author, "ghost");

        let err_response = json!({
            "errors": [{ "message": "API rate limit exceeded" }]
        });
        let err = parse_review_threads_page(&err_response, 42, "feat-a", HEAD).unwrap_err();
        assert!(err.to_string().contains("API rate limit exceeded"));

        let typed_rate_limit = json!({
            "errors": [{ "type": "RATE_LIMITED", "message": "quota exhausted" }]
        });
        let err = check_graphql_errors(&typed_rate_limit).unwrap_err();
        assert!(is_rate_limit_error(&err), "{err:#}");
    }

    #[test]
    fn review_thread_parsing_validates_untrusted_fields_and_pagination_cursor() {
        let bad_sha = json!({
            "data": {
                "repository": {
                    "pullRequest": {
                        "headRefOid": "not-a-sha",
                        "reviewThreads": {
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": []
                        }
                    }
                }
            }
        });
        assert!(parse_review_threads_page(&bad_sha, 42, "feat-a", HEAD).is_err());

        let bad_path = json!({
            "id": "PRRT_1",
            "isResolved": false,
            "path": "../etc/passwd",
            "comments": {
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": []
            }
        });
        assert!(parse_review_thread_node(&bad_path, 42, "feat-a", HEAD).is_err());

        let missing_cursor = json!({
            "id": "PRRT_1",
            "isResolved": false,
            "path": "src/lib.rs",
            "comments": {
                "pageInfo": { "hasNextPage": true, "endCursor": null },
                "nodes": []
            }
        });
        assert!(parse_review_thread_node(&missing_cursor, 42, "feat-a", HEAD).is_err());
    }
}
