//! Pinned GitHub reads, explicit PR transport/checkout, and non-retrying PR mutations.

mod checkout;
mod graphql;
mod parse;
mod process;
mod rate_limit;
mod transport;

#[allow(unused_imports)]
pub(crate) use graphql::{ReviewThreadsPage, parse_review_thread_node, parse_review_threads_page};
pub use parse::parse_pr_number;
pub(crate) use parse::{
    reviewer_payload, validate_bookmark, validate_login, validate_pr_url, validate_repo,
    validate_requested_reviewer, validate_sha,
};
pub use process::{checkout_sha, with_background_deadlines, workspace_git_dir, workspace_root};
pub(crate) use rate_limit::{PollBackoff, graphql_rate_limit_status, is_rate_limit_error};

use crate::model::{ChangedFile, PullRequest};
use anyhow::{Context, Result, bail, ensure};
use parse::{
    ListedPr, Target, check_file_count, decode_pages, explicit_target, has_pending_review,
    map_branch_pr, map_pr, map_repo_view, map_workflow_run, parse_pr_spec, parse_repo_spec,
    percent_encode_query_value, required_string, select_discovery_bookmark, select_pr,
    validate_host, validate_path,
};
use process::{clear_git_context, command_path, gh_command, jj_command, run, run_with_input, text};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

const API_VERSION: &str = "X-GitHub-Api-Version: 2022-11-28";
const BOOKMARK_TEMPLATE: &str =
    r#"if(!remote && !name.starts_with("zed-pr-review/"), name ++ "\t" ++ conflict ++ "\n")"#;

#[derive(Clone, Debug)]
pub struct Client {
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub host: String,
    pub repo: String,
    pub reviewer: String,
}

pub(crate) struct ReadyState {
    pub pr: PullRequest,
    pub draft: bool,
    pub node_id: String,
    pub base_ref: String,
    pub requested_reviewers: Option<Vec<String>>,
    pub requested_teams: Option<Vec<String>>,
}

impl ReadyState {
    /// Return `Some(true)` if `reviewer` is present in the PR's requested reviewers/teams,
    /// `Some(false)` if the response included the corresponding list and `reviewer` is absent,
    /// or `None` if the response omitted that field.
    pub(crate) fn has_requested_reviewer(&self, reviewer: &str) -> Option<bool> {
        if let Some((_, team)) = reviewer.split_once('/') {
            self.requested_teams
                .as_ref()
                .map(|teams| teams.iter().any(|slug| slug.eq_ignore_ascii_case(team)))
        } else {
            self.requested_reviewers.as_ref().map(|users| {
                users
                    .iter()
                    .any(|login| login.eq_ignore_ascii_case(reviewer))
            })
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchPrState {
    Open,
    Closed,
    Merged,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchPr {
    pub number: u64,
    pub node_id: String,
    pub state: BranchPrState,
    pub draft: bool,
    pub title: String,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub url: String,
    pub author: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowRun {
    pub id: u64,
    pub workflow_id: u64,
    pub name: String,
    pub event: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub html_url: String,
}

pub(super) struct RecordedRevision {
    pub(super) commit_id: String,
    pub(super) empty_parent: Option<String>,
}

impl RecordedRevision {
    fn read(root: &Path, sha: &str) -> Result<Self> {
        validate_sha(sha)?;
        let output = text(run(
            jj_command(root).args([
                "log",
                "-r",
                sha,
                "--no-graph",
                "-T",
                r#"commit_id ++ "\t" ++ conflict ++ "\t" ++ empty ++ "\t" ++ parents.map(|parent| parent.commit_id()).join(" ")"#,
            ]),
            "inspect the recorded jj commit and its parents without snapshotting",
        )?)?;
        let revision = Self::parse(&output)?;
        ensure!(
            revision.commit_id.eq_ignore_ascii_case(sha),
            "jj returned a different commit from the captured revision"
        );
        Ok(revision)
    }

    pub(super) fn parse(output: &str) -> Result<Self> {
        let fields: Vec<_> = output.trim_end_matches(['\r', '\n']).split('\t').collect();
        ensure!(fields.len() == 4, "Invalid recorded jj revision output");
        validate_sha(fields[0])?;
        let conflict: bool = fields[1].parse().context("Invalid jj conflict flag")?;
        let empty: bool = fields[2].parse().context("Invalid jj empty flag")?;
        let parents: Vec<_> = if fields[3].is_empty() {
            Vec::new()
        } else {
            fields[3].split(' ').collect()
        };
        for parent in &parents {
            validate_sha(parent)?;
        }
        // jj's empty flag compares against the merged parent tree. A merge is
        // never an acceptable wrapper, even when that comparison is empty.
        let empty_parent = match parents.as_slice() {
            [parent] if empty && !conflict => Some(parent.to_ascii_lowercase()),
            _ => None,
        };
        Ok(Self {
            commit_id: fields[0].to_ascii_lowercase(),
            empty_parent,
        })
    }

    fn matches(&self, head: &str) -> bool {
        self.commit_id.eq_ignore_ascii_case(head)
            || self
                .empty_parent
                .as_ref()
                .is_some_and(|parent| parent.eq_ignore_ascii_case(head))
    }
}

impl Client {
    /// Discover a PR at recorded jj `@` or its sole parent when `@` is empty and
    /// conflict-free. Never snapshot, fetch, or check out.
    /// An unqualified `--repo owner/repo` uses github.com unless a PR URL supplies a host.
    pub fn discover(
        directory: &Path,
        pr: Option<&str>,
        repo: Option<&str>,
    ) -> Result<(Self, PullRequest)> {
        let (client, pull) = Self::discover_revision(directory, pr, repo, None)?;
        client.ensure_checkout(&pull)?;
        Ok((client, pull))
    }

    /// Discover a PR for a previously captured jj `@`, even if the checkout moves.
    /// The caller must capture the actual `head_sha` before discovery. It must
    /// equal the PR head or be its empty, conflict-free single-parent child;
    /// no live `@` check follows.
    pub fn discover_at(
        directory: &Path,
        pr: Option<&str>,
        repo: Option<&str>,
        head_sha: &str,
    ) -> Result<(Self, PullRequest)> {
        Self::discover_revision(directory, pr, repo, Some(head_sha))
    }

    fn discover_revision(
        directory: &Path,
        pr: Option<&str>,
        repo: Option<&str>,
        captured_head: Option<&str>,
    ) -> Result<(Self, PullRequest)> {
        let explicit_pr = pr.map(parse_pr_spec).transpose()?;
        let explicit_repo = repo.map(parse_repo_spec).transpose()?;
        // Reject conflicting explicit arguments before invoking any subprocess.
        let explicit_target = explicit_target(explicit_pr.as_ref(), explicit_repo.as_ref())?;
        let root = workspace_root(directory)?;
        let head_sha = match captured_head {
            Some(sha) => {
                validate_sha(sha)?;
                sha.to_ascii_lowercase()
            }
            None => checkout_sha(&root)?,
        };
        // Capture the relationship before any GitHub call. Later checkout moves
        // must not change discover_at's interpretation of the initial revision.
        let revision = RecordedRevision::read(&root, &head_sha)?;
        let lookup = if explicit_pr.is_none() {
            Some(select_discovery_bookmark(&revision, |sha| {
                text(run(
                    jj_command(&root).args([
                        "bookmark",
                        "list",
                        "-r",
                        sha,
                        "--template",
                        BOOKMARK_TEMPLATE,
                    ]),
                    "list local bookmarks at the captured jj revision",
                )?)
            })?)
        } else {
            None
        };
        let mut client = Self::in_workspace(&root, explicit_target)?;
        let listed = if let Some((lookup_sha, bookmark)) = &lookup {
            let response = run(
                gh_command(&client.root, Some(&client.host)).args([
                    "pr",
                    "list",
                    "--repo",
                    &client.repo_argument(),
                    "--head",
                    bookmark,
                    "--state",
                    "open",
                    "--limit",
                    "100",
                    "--json",
                    "number,headRefOid,url,headRepository,headRepositoryOwner",
                ]),
                "find an open PR for the local bookmark",
            )?;
            let candidates: Vec<ListedPr> =
                serde_json::from_slice(&response).context("Invalid gh pr list JSON")?;
            Some(select_pr(candidates, lookup_sha, &client.target())?)
        } else {
            None
        };
        let number = match (&explicit_pr, &listed) {
            (Some(spec), _) => spec.number,
            (_, Some(candidate)) => candidate.number,
            _ => bail!("No PR was selected"),
        };
        let pull = client.read_pr(number)?;
        ensure!(
            revision.matches(&pull.head_sha),
            "Captured jj @ {} is neither PR head {} nor its empty, conflict-free single-parent child; open the PR again",
            head_sha,
            pull.head_sha
        );
        if let (Some((lookup_sha, bookmark)), Some(listed)) = (&lookup, &listed) {
            ensure!(
                pull.head_sha == *lookup_sha,
                "PR head changed during discovery; retry with an explicit --pr"
            );
            ensure!(
                pull.head_ref == *bookmark
                    && pull.head_repo.eq_ignore_ascii_case(&listed.head_repo),
                "PR source changed during discovery; retry with an explicit --pr"
            );
        }
        client.reviewer = pull.reviewer.clone();
        client.check_identity(&pull)?;
        Ok((client, pull))
    }

    /// Resolve an explicit PR independently of the recorded `@` and local bookmarks.
    /// This does not fetch, snapshot, or change the working copy.
    pub fn resolve(directory: &Path, pr: &str, repo: Option<&str>) -> Result<(Self, PullRequest)> {
        let spec = parse_pr_spec(pr)?;
        let repo = repo.map(parse_repo_spec).transpose()?;
        let target = explicit_target(Some(&spec), repo.as_ref())?;
        let mut client = Self::in_workspace(directory, target)?;
        let pull = client.read_pr(spec.number)?;
        client.reviewer = pull.reviewer.clone();
        Ok((client, pull))
    }

    /// Resolve the repository and authenticated GitHub user for a workspace
    /// without requiring an existing PR on `@`.
    pub fn for_workspace(directory: &Path, repo: Option<&str>) -> Result<Self> {
        let repo = repo.map(parse_repo_spec).transpose()?;
        let target = explicit_target(None, repo.as_ref())?;
        let mut client = Self::in_workspace(directory, target)?;
        client.reviewer = client.authenticated_reviewer()?;
        Ok(client)
    }

    /// Resolve the repository for CI status polling without querying the
    /// authenticated GitHub user.
    pub fn for_ci(directory: &Path) -> Result<Self> {
        Self::in_workspace(directory, None)
    }

    fn in_workspace(directory: &Path, target: Option<Target>) -> Result<Self> {
        let root = workspace_root(directory)?;
        let git_dir = command_path(
            run(
                jj_command(&root).args(["git", "root"]),
                "resolve jj Git directory",
            )?,
            &root,
        )?;
        let target = match target {
            Some(target) => target,
            None => {
                // gh must use jj's backing repository, including non-colocated workspaces.
                let response = run(
                    gh_command(&root, None).env("GIT_DIR", &git_dir).args([
                        "repo",
                        "view",
                        "--json",
                        "nameWithOwner,url",
                    ]),
                    "discover GitHub repository (or supply --repo [HOST/]owner/repo)",
                )?;
                map_repo_view(
                    &serde_json::from_slice(&response).context("Invalid gh repo view JSON")?,
                )?
            }
        };
        Ok(Self {
            root,
            git_dir,
            host: target.host,
            repo: target.repo,
            reviewer: String::new(),
        })
    }

    /// Read the current open PR and authenticated user, without requiring a checkout match.
    pub fn read_pr(&self, number: u64) -> Result<PullRequest> {
        let endpoint = self.pr_endpoint(number)?;
        let response = self.get(&endpoint)?;
        let reviewer = self.authenticated_reviewer()?;
        map_pr(&response, &self.target(), number, &reviewer)
    }

    pub(crate) fn read_ready_state(&self, number: u64) -> Result<ReadyState> {
        let response = self.get(&self.pr_endpoint(number)?)?;
        let reviewer = if self.reviewer.is_empty() {
            self.authenticated_reviewer()?
        } else {
            self.reviewer.clone()
        };
        let node_id = required_string(&response, "node_id")?;
        let base_ref = required_string(&response["base"], "ref")?;
        ensure!(
            !node_id.trim().is_empty(),
            "PR response has an empty node_id"
        );
        ensure!(
            !base_ref.trim().is_empty(),
            "PR response has an empty base ref"
        );
        let requested_reviewers = response
            .get("requested_reviewers")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("login").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            });
        let requested_teams = response
            .get("requested_teams")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("slug").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            });
        Ok(ReadyState {
            pr: map_pr(&response, &self.target(), number, &reviewer)?,
            draft: response["draft"]
                .as_bool()
                .context("PR response is missing a boolean draft field")?,
            node_id: node_id.to_owned(),
            base_ref: base_ref.to_owned(),
            requested_reviewers,
            requested_teams,
        })
    }

    pub(crate) fn mark_ready(&self, state: &ReadyState) -> Result<()> {
        self.check_identity(&state.pr)?;
        self.mark_pr_ready(&state.node_id)
    }

    /// List all PRs (open, closed, merged) for a head branch in this repository.
    pub fn list_prs_for_head(&self, head: &str) -> Result<Vec<BranchPr>> {
        self.validate_target()?;
        validate_bookmark(head)?;
        let owner = self
            .repo
            .split_once('/')
            .map(|(owner, _)| owner)
            .context("Repository must be OWNER/REPO")?;
        let head_filter = percent_encode_query_value(&format!("{owner}:{head}"));
        let endpoint = format!(
            "repos/{}/pulls?state=all&head={head_filter}&per_page=100",
            self.repo
        );
        let items: Vec<Value> = self.get_pages(&endpoint)?;
        items
            .iter()
            .map(|item| map_branch_pr(item, &self.target()))
            .collect()
    }

    /// Create a new PR in this repository.
    pub fn create_pr(
        &self,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<BranchPr> {
        self.validate_target()?;
        validate_bookmark(head)?;
        validate_bookmark(base)?;
        let endpoint = format!("repos/{}/pulls", self.repo);
        let payload = json!({
            "head": head,
            "base": base,
            "title": title,
            "body": body,
            "draft": draft,
        });
        let response = self.send_json("POST", &endpoint, &payload)?;
        map_branch_pr(&response, &self.target())
    }

    /// Update an existing PR's base, title, and/or state. Never touches `body`.
    pub fn update_pr(
        &self,
        number: u64,
        base: Option<&str>,
        title: Option<&str>,
        state: Option<&str>,
    ) -> Result<BranchPr> {
        let endpoint = self.pr_endpoint(number)?;
        let mut map = serde_json::Map::new();
        if let Some(base) = base {
            validate_bookmark(base)?;
            map.insert("base".to_owned(), Value::String(base.to_owned()));
        }
        if let Some(title) = title {
            map.insert("title".to_owned(), Value::String(title.to_owned()));
        }
        if let Some(state) = state {
            map.insert("state".to_owned(), Value::String(state.to_owned()));
        }
        ensure!(
            !map.is_empty(),
            "update_pr requires at least one field to update"
        );
        let response = self.send_json("PATCH", &endpoint, &Value::Object(map))?;
        map_branch_pr(&response, &self.target())
    }

    /// List GitHub Actions workflow runs for a commit SHA in this repository.
    pub fn list_workflow_runs_for_sha(&self, head_sha: &str) -> Result<Vec<WorkflowRun>> {
        self.validate_target()?;
        validate_sha(head_sha)?;
        let endpoint = format!(
            "repos/{}/actions/runs?head_sha={head_sha}&per_page=100",
            self.repo
        );
        let response = self.get(&endpoint)?;
        let runs = response
            .get("workflow_runs")
            .and_then(Value::as_array)
            .context("Invalid GitHub workflow runs response")?;
        runs.iter().map(map_workflow_run).collect()
    }

    /// Re-run all jobs in a GitHub Actions workflow run.
    pub fn rerun_workflow_run(&self, run_id: u64) -> Result<()> {
        self.validate_target()?;
        ensure!(run_id > 0, "Workflow run ID must be positive");
        let endpoint = format!("repos/{}/actions/runs/{run_id}/rerun", self.repo);
        let mut command = self.api_command("POST", &endpoint)?;
        run(
            &mut command,
            "re-run GitHub Actions workflow run (check gh authentication and repository access)",
        )?;
        Ok(())
    }

    pub(crate) fn request_reviewer(&self, pr: &PullRequest, reviewer: &str) -> Result<()> {
        let payload = reviewer_payload(&pr.repo, reviewer)?;
        self.check_identity(pr)?;
        // REST adds requests without replacing concurrent requests by other users.
        let endpoint = format!("{}/requested_reviewers", self.pr_endpoint(pr.number)?);
        self.post_json(&endpoint, &payload)?;
        Ok(())
    }

    /// Authenticate recovery without requiring an open PR or a local checkout.
    pub fn authenticated_reviewer(&self) -> Result<String> {
        let user = self.get("user")?;
        let reviewer = required_string(&user, "login")?;
        validate_login(reviewer)?;
        ensure!(
            self.reviewer.is_empty() || self.reviewer.eq_ignore_ascii_case(reviewer),
            "Authenticated GitHub user changed; rediscover the PR before continuing"
        );
        Ok(reviewer.to_owned())
    }

    /// Check identity and whether recorded jj `@` is the pinned PR head or its
    /// empty, conflict-free single-parent child, without snapshotting or importing
    /// refs. Inspection failures are errors, not checkout mismatches.
    pub fn checkout_matches(&self, pr: &PullRequest) -> Result<bool> {
        self.check_identity(pr)?;
        let actual = checkout_sha(&self.root)?;
        Ok(RecordedRevision::read(&self.root, &actual)?.matches(&pr.head_sha))
    }

    /// Require a matching recorded checkout without mutating the workspace.
    pub fn ensure_checkout(&self, pr: &PullRequest) -> Result<()> {
        ensure!(
            self.checkout_matches(pr)?,
            "Recorded jj @ is neither the pinned PR head {} nor its empty, conflict-free single-parent child; open the PR again",
            pr.head_sha
        );
        Ok(())
    }

    /// Read the recorded working-copy commit without snapshotting or importing Git refs.
    pub fn checkout_commit(&self) -> Result<String> {
        checkout_sha(&self.root)
    }

    pub(crate) fn pinned_base_ref(&self, pr: &PullRequest) -> Result<String> {
        let response = self.get(&self.pr_endpoint(pr.number)?)?;
        let reviewer = self.authenticated_reviewer()?;
        let current = map_pr(&response, &self.target(), pr.number, &reviewer)?;
        ensure!(
            pr.same_revision(&current),
            "PR head, base, source, or reviewer changed; resolve the PR again"
        );
        let base_ref = required_string(&response["base"], "ref")?;
        validate_bookmark(base_ref)?;
        Ok(base_ref.to_owned())
    }

    pub fn files(&self, number: u64) -> Result<Vec<ChangedFile>> {
        let files = self.get_pages::<ChangedFile>(&format!(
            "{}/files?per_page=100",
            self.pr_endpoint(number)?
        ))?;
        check_file_count(files.len())?;
        for file in &files {
            validate_path(&file.filename)?;
            if let Some(previous) = &file.previous_filename {
                validate_path(previous)?;
            }
        }
        Ok(files)
    }

    pub fn pending_review(&self, number: u64) -> Result<bool> {
        validate_login(&self.reviewer)?;
        has_pending_review(&self.reviews(number)?, &self.reviewer)
    }

    /// Send exactly one POST. The caller must record uncertainty *before* this call.
    /// `payload.commit_id` must name the pinned head. Errors must be reconciled, not retried.
    pub fn submit(&self, pr: &PullRequest, payload: &Value) -> Result<Value> {
        self.check_identity(pr)?;
        ensure!(
            payload
                .get("commit_id")
                .and_then(Value::as_str)
                .is_some_and(|sha| sha.eq_ignore_ascii_case(&pr.head_sha)),
            "Review payload commit_id must equal the pinned PR head"
        );
        let endpoint = format!("{}/reviews", self.pr_endpoint(pr.number)?);
        self.post_json(&endpoint, payload)
    }

    fn post_json(&self, endpoint: &str, payload: &Value) -> Result<Value> {
        self.send_json("POST", endpoint, payload)
    }

    fn send_json(&self, method: &str, endpoint: &str, payload: &Value) -> Result<Value> {
        let body = serde_json::to_vec(payload).context("Cannot encode GitHub request")?;
        let mut command = self.api_command(method, endpoint)?;
        command.args(["--input", "-"]);
        let bytes = run_with_input(
            &mut command,
            &body,
            "complete GitHub mutation; outcome may be uncertain, check GitHub before retrying (no retry was attempted)",
        )?;
        serde_json::from_slice(&bytes).context(
            "Invalid GitHub response JSON; outcome is uncertain, check GitHub before retrying",
        )
    }

    pub fn reviews(&self, number: u64) -> Result<Vec<Value>> {
        self.get_pages(&format!(
            "{}/reviews?per_page=100",
            self.pr_endpoint(number)?
        ))
    }

    pub fn review_comments(&self, number: u64, id: u64) -> Result<Vec<Value>> {
        ensure!(id > 0, "Review ID must be positive");
        self.get_pages(&format!(
            "{}/reviews/{id}/comments?per_page=100",
            self.pr_endpoint(number)?
        ))
    }

    fn target(&self) -> Target {
        Target {
            host: self.host.clone(),
            repo: self.repo.clone(),
        }
    }

    fn repo_argument(&self) -> String {
        format!("{}/{}", self.host, self.repo)
    }

    fn pr_endpoint(&self, number: u64) -> Result<String> {
        self.validate_target()?;
        ensure!(number > 0, "PR number must be positive");
        Ok(format!("repos/{}/pulls/{number}", self.repo))
    }

    pub(super) fn validate_target(&self) -> Result<()> {
        validate_host(&self.host)?;
        validate_repo(&self.repo)
    }

    /// Validate optional selectors against a pinned tab without discovery or any I/O.
    /// Explicit arguments may confirm the registered PR, but must never rebind it.
    pub fn check_explicit_pr(
        &self,
        pr: &PullRequest,
        requested_pr: Option<&str>,
        requested_repo: Option<&str>,
    ) -> Result<()> {
        self.check_identity(pr)?;
        let requested_pr = requested_pr.map(parse_pr_spec).transpose()?;
        let requested_repo = requested_repo.map(parse_repo_spec).transpose()?;
        let target = explicit_target(requested_pr.as_ref(), requested_repo.as_ref())?;
        ensure!(
            requested_pr
                .as_ref()
                .is_none_or(|requested| requested.number == pr.number),
            "--pr number does not match the registered PR; open the requested PR separately"
        );
        if let Some(target) = target {
            ensure!(
                target.host.eq_ignore_ascii_case(&pr.host)
                    && target.repo.eq_ignore_ascii_case(&pr.repo),
                "--pr/--repo target does not match the registered PR; open the requested PR separately"
            );
        }
        Ok(())
    }

    pub(crate) fn check_identity(&self, pr: &PullRequest) -> Result<()> {
        self.validate_target()?;
        ensure!(pr.number > 0, "PR number must be positive");
        ensure!(
            self.host.eq_ignore_ascii_case(&pr.host) && self.repo.eq_ignore_ascii_case(&pr.repo),
            "PR host/repository does not match this client"
        );
        validate_login(&self.reviewer)?;
        ensure!(
            self.reviewer.eq_ignore_ascii_case(&pr.reviewer),
            "PR reviewer does not match this client"
        );
        validate_sha(&pr.head_sha)?;
        validate_sha(&pr.base_sha)?;
        Ok(())
    }

    pub(super) fn git_command(&self) -> Command {
        let mut command = Command::new("git");
        clear_git_context(&mut command);
        command
            .current_dir(&self.root)
            .args(["--no-pager", "--git-dir"])
            .arg(&self.git_dir)
            // Avoid replacement refs and implicit network writes in partial clones.
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0");
        command
    }

    fn api_command(&self, method: &str, endpoint: &str) -> Result<Command> {
        self.validate_target()?;
        ensure!(
            !endpoint.is_empty() && !endpoint.starts_with('-'),
            "Invalid GitHub API endpoint"
        );
        let mut command = gh_command(&self.root, Some(&self.host));
        command.args([
            "api",
            "--hostname",
            &self.host,
            "--method",
            method,
            "--header",
            "Accept: application/vnd.github+json",
            "--header",
            API_VERSION,
            endpoint,
        ]);
        Ok(command)
    }

    pub(crate) fn get(&self, endpoint: &str) -> Result<Value> {
        let bytes = run(
            &mut self.api_command("GET", endpoint)?,
            "read GitHub API (check gh authentication and repository access)",
        )?;
        serde_json::from_slice(&bytes).context("Invalid GitHub API JSON")
    }

    pub(crate) fn get_text(&self, endpoint: &str) -> Result<String> {
        let bytes = run(
            &mut self.api_command("GET", endpoint)?,
            "read GitHub API text (check gh authentication and repository access)",
        )?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub(crate) fn graphql(&self, query: &str, variables: &Value) -> Result<Value> {
        let body = serde_json::to_vec(&json!({
            "query": query,
            "variables": variables,
        }))
        .context("Cannot encode GitHub GraphQL request")?;
        let mut command = self.api_command("POST", "graphql")?;
        command.args(["--input", "-"]);
        let bytes = run_with_input(
            &mut command,
            &body,
            "read GitHub GraphQL API (check gh authentication and repository access)",
        )?;
        serde_json::from_slice(&bytes).context("Invalid GitHub GraphQL JSON")
    }

    pub(crate) fn get_pages<T: DeserializeOwned>(&self, endpoint: &str) -> Result<Vec<T>> {
        let bytes = run(
            self.api_command("GET", endpoint)?
                .args(["--paginate", "--slurp"]),
            "read paginated GitHub API (check gh authentication and repository access)",
        )?;
        decode_pages(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use process::background_timeout_for;
    use serde_json::json;
    use std::time::Duration;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const BASE: &str = "abcdef0123456789abcdef0123456789abcdef01";

    fn target() -> Target {
        Target {
            host: "github.com".into(),
            repo: "upstream/project".into(),
        }
    }

    fn client() -> Client {
        Client {
            root: PathBuf::from("/unused/workspace"),
            git_dir: PathBuf::from("/unused/git"),
            host: target().host,
            repo: target().repo,
            reviewer: "reviewer".into(),
        }
    }

    fn pull_json() -> Value {
        json!({
            "number": 42, "state": "open", "merged": false, "merged_at": null,
            "html_url": "https://github.com/upstream/project/pull/42",
            "title": "Handle café paths", "user": { "login": "author" },
            "head": { "sha": HEAD, "ref": "feature/topic", "repo": { "full_name": "contributor/project" } },
            "base": { "sha": BASE, "repo": { "full_name": "upstream/project" } }
        })
    }

    #[test]
    fn background_deadlines_skip_quick_local_commands_and_foreground() -> Result<()> {
        let client = client();
        let gh = client.api_command("GET", "user")?;
        let fetch = client.pr_fetch_command_for(&client.repo);
        assert_eq!(background_timeout_for(&gh), None);
        assert_eq!(background_timeout_for(&fetch), None);
        with_background_deadlines(|| {
            assert_eq!(background_timeout_for(&gh), Some(Duration::from_secs(60)));
            assert_eq!(
                background_timeout_for(&fetch),
                Some(Duration::from_secs(60))
            );
            assert_eq!(
                background_timeout_for(client.git_command().arg("for-each-ref")),
                None
            );
            assert_eq!(
                background_timeout_for(jj_command(&client.root).arg("root")),
                None
            );
            Ok(())
        })?;
        assert_eq!(background_timeout_for(&gh), None);
        assert_eq!(background_timeout_for(&fetch), None);
        Ok(())
    }

    #[test]
    fn explicit_selectors_must_match_the_registered_pr_without_io() -> Result<()> {
        // This client has nonexistent workspace paths, so successful checks cannot
        // depend on GitHub discovery, Git, jj, or local workspace state.
        let mut client = client();
        let mut pr = map_pr(&pull_json(), &target(), 42, "reviewer")?;
        for (requested_pr, requested_repo) in [
            (None, None),
            (Some("42"), None),
            (Some("042"), Some("upstream/project")),
            (None, Some("GITHUB.COM/Upstream/Project")),
            (Some("https://GITHUB.COM/Upstream/Project/pull/42/"), None),
            (
                Some("https://github.com/upstream/project/pull/42"),
                Some("upstream/project"),
            ),
        ] {
            client.check_explicit_pr(&pr, requested_pr, requested_repo)?;
        }
        for (requested_pr, requested_repo) in [
            (Some("43"), None),
            (Some("https://github.com/upstream/project/pull/43"), None),
            (Some("https://ghe.example/upstream/project/pull/42"), None),
            (Some("https://github.com/other/project/pull/42"), None),
            (None, Some("ghe.example/upstream/project")),
            (None, Some("other/project")),
            (Some("42"), Some("other/project")),
            (
                Some("https://github.com/upstream/project/pull/42"),
                Some("other/project"),
            ),
            (Some("0"), None),
            (None, Some("invalid")),
        ] {
            assert!(
                client
                    .check_explicit_pr(&pr, requested_pr, requested_repo)
                    .is_err(),
                "{requested_pr:?}, {requested_repo:?}"
            );
        }
        let mut wrong_client = client.clone();
        wrong_client.repo = "other/project".into();
        assert!(wrong_client.check_explicit_pr(&pr, None, None).is_err());
        wrong_client = client.clone();
        wrong_client.reviewer = "someone-else".into();
        assert!(wrong_client.check_explicit_pr(&pr, None, None).is_err());

        // Preserve explicit_target's existing host default: a bare --repo means
        // github.com unless a PR URL supplies the host.
        client.host = "ghe.example".into();
        pr.host = "GHE.EXAMPLE".into();
        client.check_explicit_pr(&pr, Some("42"), None)?;
        client.check_explicit_pr(&pr, None, Some("GHE.example/Upstream/Project"))?;
        client.check_explicit_pr(
            &pr,
            Some("https://ghe.example/upstream/project/pull/42"),
            Some("upstream/project"),
        )?;
        assert!(
            client
                .check_explicit_pr(&pr, None, Some("upstream/project"))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn recorded_revision_accepts_only_the_exact_head_or_an_empty_direct_child() {
        let revision = RecordedRevision::parse(&format!("{HEAD}\tfalse\ttrue\t{BASE}")).unwrap();
        assert!(revision.matches(HEAD));
        assert!(revision.matches(&HEAD.to_ascii_uppercase()));
        assert!(revision.matches(BASE));
        assert!(revision.matches(&BASE.to_ascii_uppercase()));
        assert!(!revision.matches(&"f".repeat(40)));

        for (conflict, empty, parents) in [
            (false, false, BASE.to_owned()),
            (true, true, BASE.to_owned()),
            (true, false, BASE.to_owned()),
            (false, true, String::new()),
            (false, true, format!("{BASE} {}", "f".repeat(40))),
            (false, true, "f".repeat(40)),
        ] {
            let output = format!("{HEAD}\t{conflict}\t{empty}\t{parents}");
            let revision = RecordedRevision::parse(&output).unwrap();
            assert!(
                revision.matches(HEAD),
                "Exact matches remain valid: {output}"
            );
            assert!(!revision.matches(BASE), "{output}");
        }
    }

    #[test]
    fn recorded_revision_output_is_strict_and_normalizes_full_ids() {
        let revision = RecordedRevision::parse(&format!(
            "{}\tfalse\ttrue\t{}\n",
            HEAD.to_ascii_uppercase(),
            BASE.to_ascii_uppercase()
        ))
        .unwrap();
        assert_eq!(revision.commit_id, HEAD);
        assert_eq!(revision.empty_parent.as_deref(), Some(BASE));
        let sha256 = "a".repeat(64);
        let revision = RecordedRevision::parse(&format!("{sha256}\tfalse\ttrue\t")).unwrap();
        assert!(revision.matches(&sha256));
        assert!(revision.empty_parent.is_none());

        for output in [
            String::new(),
            format!("{HEAD}\tfalse\ttrue"),
            format!("{HEAD}\tfalse\ttrue\t{BASE}\textra"),
            format!("{HEAD}\tunknown\ttrue\t{BASE}"),
            format!("{HEAD}\tfalse\tunknown\t{BASE}"),
            format!("short\tfalse\ttrue\t{BASE}"),
            format!("{HEAD}\tfalse\ttrue\tshort"),
            format!("{HEAD}\tfalse\ttrue\t{BASE} "),
            format!("{HEAD}\tfalse\ttrue\t{BASE}  {BASE}"),
            format!("{HEAD}\tfalse\ttrue\t{BASE}\n{HEAD}\tfalse\ttrue\t{BASE}"),
        ] {
            assert!(RecordedRevision::parse(&output).is_err(), "{output:?}");
        }
    }

    #[test]
    fn commands_use_explicit_get_host_headers_and_pagination_without_a_shell() {
        let client = client();
        assert!(client.api_command("GET", "-X").is_err());
        assert!(client.api_command("GET", "--paginate").is_err());
        assert!(client.api_command("GET", "").is_err());

        let mut command = client
            .api_command("GET", "repos/upstream/project/pulls/42/files?per_page=100")
            .unwrap();
        command.args(["--paginate", "--slurp"]);
        assert_eq!(command.get_program(), "gh");
        let args: Vec<_> = command.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.windows(2).any(|w| w == ["--method", "GET"]));
        assert!(args.windows(2).any(|w| w == ["--hostname", "github.com"]));
        assert!(args.contains(&API_VERSION));
        for (name, value) in [
            ("GH_HOST", "github.com"),
            ("GH_PROMPT_DISABLED", "1"),
            ("GH_PAGER", "cat"),
        ] {
            assert!(
                command
                    .get_envs()
                    .any(|(key, val)| key == name && val == Some(std::ffi::OsStr::new(value)))
            );
        }
        assert!(
            command
                .get_envs()
                .any(|(key, val)| key == "GH_REPO" && val.is_none())
        );
        let git = client.git_command();
        assert!(
            git.get_envs()
                .any(|(key, val)| key == "GIT_NO_LAZY_FETCH"
                    && val == Some(std::ffi::OsStr::new("1")))
        );
        let jj = jj_command(&client.root);
        assert!(jj.get_args().any(|arg| arg == "--ignore-working-copy"));
    }

    #[test]
    fn rejects_wrong_client_and_unpinned_submission_before_any_io() {
        let client = client();
        let mut pr = map_pr(&pull_json(), &target(), 42, "reviewer").unwrap();
        assert!(client.check_identity(&pr).is_ok());
        assert!(client.submit(&pr, &json!({"event": "COMMENT"})).is_err());
        assert!(client.submit(&pr, &json!({"commit_id": BASE})).is_err());
        pr.reviewer = "someone-else".into();
        assert!(client.check_identity(&pr).is_err());
        assert!(
            client
                .checkout_matches(&pr)
                .unwrap_err()
                .to_string()
                .contains("reviewer does not match")
        );
        assert!(
            client
                .ensure_checkout(&pr)
                .unwrap_err()
                .to_string()
                .contains("reviewer does not match")
        );
        pr.reviewer = "reviewer".into();
        pr.repo = "other/project".into();
        assert!(client.check_identity(&pr).is_err());
        assert!(client.pr_endpoint(0).is_err());
        assert!(client.review_comments(42, 0).is_err());
    }
}
