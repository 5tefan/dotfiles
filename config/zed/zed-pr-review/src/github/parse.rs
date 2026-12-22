//! Validation, URL/spec parsing, and REST response mapping for GitHub resources.

use super::{BranchPr, BranchPrState, RecordedRevision, WorkflowRun};
use crate::model::PullRequest;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) host: String,
    pub(super) repo: String,
}

#[derive(Debug)]
pub(super) struct RepoSpec {
    pub(super) host: Option<String>,
    pub(super) repo: String,
}

#[derive(Debug)]
pub(super) struct PrSpec {
    pub(super) target: Option<Target>,
    pub(super) number: u64,
}

pub(super) fn validate_host(host: &str) -> Result<()> {
    ensure!(
        !host.is_empty()
            && host.len() <= 253
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.as_bytes()[0].is_ascii_alphanumeric()
                    && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            }),
        "Invalid GitHub hostname; use a DNS hostname without credentials, port, or path"
    );
    Ok(())
}

pub(crate) fn validate_repo(repo: &str) -> Result<()> {
    let parts: Vec<_> = repo.split('/').collect();
    ensure!(parts.len() == 2, "Repository must be owner/repo");
    let owner = parts[0];
    ensure!(
        !owner.is_empty()
            && owner.as_bytes()[0].is_ascii_alphanumeric()
            && owner.as_bytes()[owner.len() - 1].is_ascii_alphanumeric()
            && owner
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
        "Invalid repository owner"
    );
    let name = parts[1];
    ensure!(
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
        "Invalid repository name"
    );
    Ok(())
}

pub(crate) fn reviewer_payload(repo: &str, reviewer: &str) -> Result<Value> {
    validate_requested_reviewer(reviewer)?;
    if let Some((owner, team)) = reviewer.split_once('/') {
        ensure!(
            repo.split_once('/')
                .is_some_and(|(repo_owner, _)| repo_owner.eq_ignore_ascii_case(owner)),
            "Reviewer team must belong to the base repository's organization"
        );
        Ok(json!({"team_reviewers": [team]}))
    } else {
        Ok(json!({"reviewers": [reviewer]}))
    }
}

pub(crate) fn validate_requested_reviewer(reviewer: &str) -> Result<()> {
    if let Some((owner, team)) = reviewer.split_once('/') {
        validate_login(owner).context("Invalid reviewer organization")?;
        ensure!(
            !team.is_empty()
                && team.as_bytes()[0].is_ascii_alphanumeric()
                && team
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
            "Invalid reviewer team; use organization/team-slug"
        );
    } else {
        validate_login(reviewer)
            .context("Invalid reviewer; use a login or organization/team-slug")?;
    }
    Ok(())
}

pub(crate) fn validate_login(login: &str) -> Result<()> {
    let name = login.strip_suffix("[bot]").unwrap_or(login);
    ensure!(
        !name.is_empty()
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
        "Invalid GitHub login"
    );
    Ok(())
}

pub(crate) fn validate_sha(sha: &str) -> Result<()> {
    ensure!(
        matches!(sha.len(), 40 | 64) && sha.bytes().all(|c| c.is_ascii_hexdigit()),
        "Expected a full hexadecimal Git object ID (40 or 64 characters)"
    );
    Ok(())
}

pub(super) fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && !path.contains(['\0', '\\'])
            && !path.starts_with('/')
            && !path
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == ".."),
        "Expected a repository-relative file path without traversal"
    );
    Ok(())
}

pub(crate) fn validate_bookmark(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name != "@"
            && !name.starts_with('-')
            && !name.ends_with('.')
            && !name.contains("..")
            && !name.contains("@{")
            && !name
                .chars()
                .any(|c| c.is_control() || c == ' ' || "~^:?*[\\".contains(c))
            && !name
                .split('/')
                .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock")),
        "Invalid local bookmark name"
    );
    Ok(())
}

pub(super) fn parse_repo_spec(value: &str) -> Result<RepoSpec> {
    let parts: Vec<_> = value.split('/').collect();
    let (host, repo) = match parts.as_slice() {
        [_, _] => (None, value.to_owned()),
        [host, owner, name] => {
            validate_host(host)?;
            (Some(host.to_ascii_lowercase()), format!("{owner}/{name}"))
        }
        _ => bail!("--repo must be [HOST/]owner/repo"),
    };
    validate_repo(&repo)?;
    Ok(RepoSpec { host, repo })
}

fn parse_number(value: &str) -> Result<u64> {
    ensure!(
        !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()),
        "PR number must contain only decimal digits"
    );
    let number = value.parse::<u64>().context("PR number is too large")?;
    ensure!(number > 0, "PR number must be positive");
    Ok(number)
}

pub fn parse_pr_number(value: &str) -> Result<u64> {
    Ok(parse_pr_spec(value)?.number)
}

pub(super) fn parse_pr_spec(value: &str) -> Result<PrSpec> {
    if let Some(url) = value.strip_prefix("https://") {
        let parts: Vec<_> = url.strip_suffix('/').unwrap_or(url).split('/').collect();
        ensure!(
            parts.len() == 5 && parts[3] == "pull",
            "PR URL must be https://HOST/owner/repo/pull/N"
        );
        validate_host(parts[0])?;
        let repo = format!("{}/{}", parts[1], parts[2]);
        validate_repo(&repo)?;
        Ok(PrSpec {
            target: Some(Target {
                host: parts[0].to_ascii_lowercase(),
                repo,
            }),
            number: parse_number(parts[4])?,
        })
    } else {
        Ok(PrSpec {
            target: None,
            number: parse_number(value)?,
        })
    }
}

pub(super) fn source_url_matches(url: &str, pr: &PullRequest) -> bool {
    parse_remote_url(url).is_ok_and(|target| {
        target.host.eq_ignore_ascii_case(&pr.host)
            && target.repo.eq_ignore_ascii_case(&pr.head_repo)
    })
}

/// Accept common HTTPS, SSH, and scp-style Git remote URLs, but not local paths.
fn parse_remote_url(value: &str) -> Result<Target> {
    let (host, path) = if let Some(rest) = value.strip_prefix("https://") {
        rest.split_once('/')
            .context("Remote URL has no repository path")?
    } else if let Some(rest) = value.strip_prefix("ssh://git@") {
        rest.split_once('/')
            .context("SSH remote URL has no repository path")?
    } else if let Some(rest) = value.strip_prefix("git@") {
        rest.split_once(':')
            .context("SSH remote URL has no repository path")?
    } else {
        bail!("Expected an HTTPS or git SSH remote URL");
    };
    validate_host(host)?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let repo = path.strip_suffix(".git").unwrap_or(path);
    validate_repo(repo)?;
    Ok(Target {
        host: host.to_ascii_lowercase(),
        repo: repo.to_owned(),
    })
}

pub(super) fn explicit_target(
    pr: Option<&PrSpec>,
    repo: Option<&RepoSpec>,
) -> Result<Option<Target>> {
    if let Some(target) = pr.and_then(|pr| pr.target.as_ref()) {
        if let Some(repo) = repo {
            ensure!(
                repo.repo.eq_ignore_ascii_case(&target.repo)
                    && repo
                        .host
                        .as_ref()
                        .is_none_or(|host| host.eq_ignore_ascii_case(&target.host)),
                "--pr URL conflicts with --repo"
            );
        }
        return Ok(Some(target.clone()));
    }
    Ok(repo.map(|repo| Target {
        host: repo.host.clone().unwrap_or_else(|| "github.com".to_owned()),
        repo: repo.repo.clone(),
    }))
}

pub(super) fn map_repo_view(value: &Value) -> Result<Target> {
    let target = parse_remote_url(required_string(value, "url")?)?;
    let name = required_string(value, "nameWithOwner")?;
    validate_repo(name)?;
    ensure!(
        target.repo.eq_ignore_ascii_case(name),
        "gh repo view returned inconsistent repository identity"
    );
    Ok(Target {
        repo: name.to_owned(),
        ..target
    })
}

pub(super) fn select_discovery_bookmark(
    revision: &RecordedRevision,
    mut list: impl FnMut(&str) -> Result<String>,
) -> Result<(String, String)> {
    for sha in std::iter::once(revision.commit_id.as_str()).chain(revision.empty_parent.as_deref())
    {
        if let Some(bookmark) = select_bookmark(&list(sha)?)? {
            return Ok((sha.to_owned(), bookmark));
        }
    }
    bail!(
        "No local bookmark points at captured jj @ or its eligible empty-child parent; supply --pr explicitly (no other ancestors are considered)"
    )
}

fn select_bookmark(output: &str) -> Result<Option<String>> {
    let mut names = Vec::new();
    for line in output.lines() {
        let (name, conflict) = line
            .split_once('\t')
            .context("Invalid jj bookmark output")?;
        validate_bookmark(name)?;
        match conflict {
            "false" => names.push(name),
            "true" => bail!(
                "A local bookmark at the lookup revision is conflicted; resolve it or supply --pr explicitly"
            ),
            _ => bail!("Invalid jj bookmark conflict flag"),
        }
    }
    ensure!(
        names.len() <= 1,
        "Multiple local bookmarks point at the lookup revision; supply --pr explicitly"
    );
    Ok(names.first().map(|name| (*name).to_owned()))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ListedPr {
    number: u64,
    head_ref_oid: String,
    url: String,
    head_repository: Option<ListedRepo>,
    head_repository_owner: Option<ListedOwner>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedRepo {
    name: String,
    name_with_owner: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListedOwner {
    login: String,
}

pub(super) struct SelectedPr {
    pub(super) number: u64,
    pub(super) head_repo: String,
}

pub(super) fn select_pr(
    candidates: Vec<ListedPr>,
    sha: &str,
    target: &Target,
) -> Result<SelectedPr> {
    ensure!(
        candidates.len() < 100,
        "PR lookup reached its 100-result limit; supply --pr explicitly to avoid an incomplete search"
    );
    let mut matching = Vec::new();
    for candidate in candidates {
        validate_sha(&candidate.head_ref_oid)?;
        if candidate.head_ref_oid.eq_ignore_ascii_case(sha) {
            matching.push(candidate);
        }
    }
    ensure!(
        !matching.is_empty(),
        "No open PR for the local bookmark has exactly the lookup commit; check the checkout or supply --pr/--repo explicitly"
    );
    ensure!(
        matching.len() == 1,
        "Multiple open PRs match the local bookmark and lookup commit; supply --pr explicitly"
    );
    let candidate = matching.pop().context("Missing selected PR")?;
    check_pr_url(&candidate.url, target, candidate.number)?;
    let repository = candidate
        .head_repository
        .context("PR head repository was deleted or is unavailable")?;
    let owner = candidate
        .head_repository_owner
        .context("PR head repository owner is unavailable")?;
    let head_repo = format!("{}/{}", owner.login, repository.name);
    validate_repo(&head_repo)?;
    if let Some(full_name) = repository.name_with_owner {
        ensure!(
            head_repo.eq_ignore_ascii_case(&full_name),
            "PR list returned inconsistent head repository identity"
        );
    }
    Ok(SelectedPr {
        number: candidate.number,
        head_repo,
    })
}

pub(super) fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("GitHub response is missing string field {key}"))
}

pub(crate) fn validate_pr_url(url: &str, host: &str, repo: &str, number: u64) -> Result<()> {
    let parts: Vec<_> = url
        .strip_prefix("https://")
        .context("PR URL must use HTTPS")?
        .trim_end_matches('/')
        .split('/')
        .collect();
    ensure!(
        number > 0
            && parts.len() == 5
            && parts[0].eq_ignore_ascii_case(host)
            && format!("{}/{}", parts[1], parts[2]).eq_ignore_ascii_case(repo)
            && parts[3] == "pull"
            && parts[4] == number.to_string(),
        "PR URL does not match its host, repository, and number"
    );
    validate_host(parts[0])?;
    validate_repo(&format!("{}/{}", parts[1], parts[2]))?;
    Ok(())
}

fn check_pr_url(url: &str, target: &Target, number: u64) -> Result<()> {
    validate_pr_url(url, &target.host, &target.repo, number)
        .context("GitHub response does not match the requested PR identity")
}

pub(super) fn percent_encode_query_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub(super) fn map_branch_pr(value: &Value, target: &Target) -> Result<BranchPr> {
    let number = value
        .get("number")
        .and_then(Value::as_u64)
        .context("GitHub PR response is missing numeric field number")?;
    ensure!(number > 0, "GitHub PR number must be positive");
    let url = required_string(value, "html_url")?;
    check_pr_url(url, target, number)?;
    let state_str = required_string(value, "state")?;
    let merged_at = value
        .get("merged_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let state = if merged_at.is_some() {
        BranchPrState::Merged
    } else if state_str == "open" {
        BranchPrState::Open
    } else {
        BranchPrState::Closed
    };
    let head_ref = required_string(&value["head"], "ref")?;
    validate_bookmark(head_ref)?;
    let head_sha = required_string(&value["head"], "sha")?;
    validate_sha(head_sha)?;
    let base_ref = required_string(&value["base"], "ref")?;
    validate_bookmark(base_ref)?;
    let title = required_string(value, "title")?;
    let author = value
        .get("user")
        .and_then(|u| u.get("login"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let draft = value.get("draft").and_then(Value::as_bool).unwrap_or(false);
    let node_id = value
        .get("node_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok(BranchPr {
        number,
        node_id,
        state,
        draft,
        title: title.to_owned(),
        head_ref: head_ref.to_owned(),
        head_sha: head_sha.to_ascii_lowercase(),
        base_ref: base_ref.to_owned(),
        url: url.to_owned(),
        author: author.to_owned(),
    })
}

pub(super) fn map_workflow_run(value: &Value) -> Result<WorkflowRun> {
    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .context("GitHub workflow run response is missing positive field id")?;
    let workflow_id = value
        .get("workflow_id")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("workflow")
        .to_owned();
    let event = value
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let conclusion = value
        .get("conclusion")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let html_url = value
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok(WorkflowRun {
        id,
        workflow_id,
        name,
        event,
        status,
        conclusion,
        html_url,
    })
}

pub(super) fn map_pr(
    value: &Value,
    target: &Target,
    number: u64,
    reviewer: &str,
) -> Result<PullRequest> {
    validate_host(&target.host)?;
    validate_repo(&target.repo)?;
    validate_login(reviewer)?;
    ensure!(
        number > 0 && value.get("number").and_then(Value::as_u64) == Some(number),
        "GitHub returned a different PR number"
    );
    ensure!(
        required_string(value, "state")? == "open"
            && value.get("merged").and_then(Value::as_bool) == Some(false)
            && value.get("merged_at").is_none_or(Value::is_null),
        "PR must be open and not merged"
    );
    let url = required_string(value, "html_url")?;
    check_pr_url(url, target, number)?;
    let head = value.get("head").context("PR response is missing head")?;
    let base = value.get("base").context("PR response is missing base")?;
    let head_sha = required_string(head, "sha")?;
    let base_sha = required_string(base, "sha")?;
    validate_sha(head_sha)?;
    validate_sha(base_sha)?;
    let head_repo = required_string(&head["repo"], "full_name")
        .context("PR head repository was deleted or is unavailable")?;
    validate_repo(head_repo)?;
    let base_repo = required_string(&base["repo"], "full_name")?;
    ensure!(
        base_repo.eq_ignore_ascii_case(&target.repo),
        "PR base repository does not match this client"
    );
    let head_ref = required_string(head, "ref")?;
    validate_bookmark(head_ref)?;
    let author = required_string(&value["user"], "login")?;
    validate_login(author)?;
    Ok(PullRequest {
        host: target.host.to_ascii_lowercase(),
        repo: target.repo.clone(),
        number,
        url: url.to_owned(),
        title: required_string(value, "title")?.to_owned(),
        head_sha: head_sha.to_ascii_lowercase(),
        base_sha: base_sha.to_ascii_lowercase(),
        head_repo: head_repo.to_owned(),
        head_ref: head_ref.to_owned(),
        author: author.to_owned(),
        reviewer: reviewer.to_owned(),
    })
}

pub(super) fn check_file_count(count: usize) -> Result<()> {
    ensure!(
        count < 3000,
        "GitHub's 3000-file limit was reached; the PR file list may be incomplete, so this PR cannot be reviewed safely"
    );
    Ok(())
}

pub(super) fn decode_pages<T: DeserializeOwned>(bytes: &[u8]) -> Result<Vec<T>> {
    let pages: Vec<Vec<T>> = serde_json::from_slice(bytes)
        .context("Expected arrays of pages from gh api --paginate --slurp")?;
    let total_len = pages.iter().map(Vec::len).sum();
    let mut items = Vec::with_capacity(total_len);
    for page in pages {
        items.extend(page);
    }
    Ok(items)
}

pub(super) fn has_pending_review(reviews: &[Value], reviewer: &str) -> Result<bool> {
    let mut pending = false;
    for review in reviews {
        let state = required_string(review, "state")?;
        let user = review
            .get("user")
            .context("Review response is missing user")?;
        // GitHub may return null for a deleted account, which cannot be our reviewer.
        if !user.is_null() {
            let login = required_string(user, "login")?;
            pending |= state == "PENDING" && login.eq_ignore_ascii_case(reviewer);
        }
    }
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ChangedFile;
    use serde_json::json;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const BASE: &str = "abcdef0123456789abcdef0123456789abcdef01";

    fn target() -> Target {
        Target {
            host: "github.com".into(),
            repo: "upstream/project".into(),
        }
    }

    fn pull_json() -> Value {
        json!({
            "number": 42, "state": "open", "merged": false, "merged_at": null,
            "html_url": "https://github.com/upstream/project/pull/42",
            "title": "Handle café paths", "user": { "login": "author" },
            "head": { "sha": HEAD, "ref": "feature/topic", "repo": { "full_name": "contributor/project" } },
            "base": { "sha": BASE, "ref": "main", "repo": { "full_name": "upstream/project" } }
        })
    }

    fn listed_json(number: u64, sha: &str, owner: &str) -> Value {
        json!({
            "number": number, "headRefOid": sha,
            "url": format!("https://github.com/upstream/project/pull/{number}"),
            "headRepository": { "name": "project", "nameWithOwner": format!("{owner}/project") },
            "headRepositoryOwner": { "login": owner }
        })
    }

    #[test]
    fn parses_common_remote_urls() {
        for url in [
            "https://GitHub.com/upstream/project",
            "https://github.com/upstream/project.git",
            "https://github.com/upstream/project.git/",
            "git@github.com:upstream/project.git",
            "ssh://git@github.com/upstream/project.git",
        ] {
            assert_eq!(parse_remote_url(url).unwrap(), target(), "{url}");
        }
        assert_eq!(
            parse_remote_url("git@git.example.org:team/.github.git").unwrap(),
            Target {
                host: "git.example.org".into(),
                repo: "team/.github".into()
            }
        );
    }

    #[test]
    fn source_remote_identity_uses_the_head_repository_and_exact_host() {
        let pr = map_pr(&pull_json(), &target(), 42, "reviewer").unwrap();
        for url in [
            "https://github.com/contributor/project.git",
            "git@GitHub.com:Contributor/Project.git",
            "ssh://git@github.com/contributor/project.git",
        ] {
            assert!(source_url_matches(url, &pr), "{url}");
        }
        for url in [
            "https://github.com/upstream/project.git",
            "https://github.example/contributor/project.git",
            "https://github.com/contributor/project-extra.git",
            "https://github.com/another/project.git",
            "https://github.com/contributor/project.git/extra",
            "https://token@github.com/contributor/project.git",
            "file:///contributor/project.git",
            "git@github-alias:contributor/project.git",
        ] {
            assert!(!source_url_matches(url, &pr), "{url}");
        }
    }

    #[test]
    fn rejects_unsafe_remote_urls() {
        for url in [
            "http://github.com/o/r",
            "file:///o/r",
            "/tmp/o/r",
            "https://token@github.com/o/r",
            "https://github.com:443/o/r",
            "https://github.com/o/../r",
            "https://github.com/o/r?x=y",
            "https://github.com/o/r#fragment",
            "https://github.com/o/%2e%2e",
            "https://github.com/o/r/extra",
            "git@github.com:../r.git",
            "ssh://other@github.com/o/r",
            "https://-host/o/r",
        ] {
            assert!(parse_remote_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn parses_and_validates_explicit_identifiers() {
        assert_eq!(parse_pr_spec("42").unwrap().number, 42);
        assert_eq!(
            parse_pr_spec("https://GHE.example/team/repo/pull/42/")
                .unwrap()
                .target
                .unwrap()
                .host,
            "ghe.example"
        );
        for bad in [
            "0",
            "-1",
            "+1",
            " 1",
            "1 ",
            "1?x",
            "18446744073709551616",
            "http://github.com/o/r/pull/1",
            "https://github.com/o/r/pull/1/files",
            "https://github.com/o/r/pull/1?x",
            "https://x@y/o/r/pull/1",
        ] {
            assert!(parse_pr_spec(bad).is_err(), "{bad}");
        }
        for good in [
            "owner/repo",
            "github.com/owner/repo",
            "ghe.example/team/.github",
            "owner/repo.name-1",
        ] {
            assert!(parse_repo_spec(good).is_ok(), "{good}");
        }
        for bad in [
            "owner",
            "owner/",
            "/repo",
            "owner/..",
            "../repo",
            "owner/%2f",
            "owner/repo?x",
            "https://github.com/o/r",
            "user@host/o/r",
            "host:443/o/r",
            "host//r",
            "a/b/c/d",
            "o/-r",
            "o/r\n",
        ] {
            assert!(parse_repo_spec(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn explicit_url_and_repo_must_agree() {
        let pr = parse_pr_spec("https://ghe.example/upstream/project/pull/42").unwrap();
        for repo in [
            "upstream/project",
            "ghe.example/upstream/project",
            "GHE.example/Upstream/Project",
        ] {
            let repo = parse_repo_spec(repo).unwrap();
            assert_eq!(
                explicit_target(Some(&pr), Some(&repo))
                    .unwrap()
                    .unwrap()
                    .host,
                "ghe.example"
            );
        }
        for repo in ["github.com/upstream/project", "contributor/project"] {
            assert!(explicit_target(Some(&pr), Some(&parse_repo_spec(repo).unwrap())).is_err());
        }
        let number = parse_pr_spec("42").unwrap();
        assert!(explicit_target(Some(&number), None).unwrap().is_none());
        assert_eq!(
            explicit_target(
                Some(&number),
                Some(&parse_repo_spec("upstream/project").unwrap())
            )
            .unwrap(),
            Some(target())
        );
    }

    #[test]
    fn repo_view_identity_is_checked() {
        assert_eq!(
            map_repo_view(&json!({ "nameWithOwner": "upstream/project", "url": "https://github.com/upstream/project" })).unwrap(),
            target()
        );
        assert!(
            map_repo_view(&json!({ "nameWithOwner": "other/project", "url": "https://github.com/upstream/project" })).is_err()
        );
    }

    #[test]
    fn discovery_bookmarks_prefer_the_exact_commit_and_only_fall_back_on_absence() {
        let revision = RecordedRevision::parse(&format!("{HEAD}\tfalse\ttrue\t{BASE}")).unwrap();
        let mut calls = Vec::new();
        let selected = select_discovery_bookmark(&revision, |sha| {
            calls.push(sha.to_owned());
            Ok("exact\tfalse\n".to_owned())
        })
        .unwrap();
        assert_eq!(selected, (HEAD.to_owned(), "exact".to_owned()));
        assert_eq!(calls, [HEAD]);

        calls.clear();
        let selected = select_discovery_bookmark(&revision, |sha| {
            calls.push(sha.to_owned());
            Ok(if sha == HEAD { "" } else { "parent\tfalse\n" }.to_owned())
        })
        .unwrap();
        assert_eq!(selected, (BASE.to_owned(), "parent".to_owned()));
        assert_eq!(calls, [HEAD, BASE]);

        for output in [
            None,
            Some("bad"),
            Some("a\ttrue\n"),
            Some("a\tfalse\nb\tfalse\n"),
        ] {
            calls.clear();
            assert!(
                select_discovery_bookmark(&revision, |sha| {
                    calls.push(sha.to_owned());
                    output
                        .map(str::to_owned)
                        .context("Failed bookmark inspection")
                })
                .is_err()
            );
            assert_eq!(calls, [HEAD]);
        }
    }

    #[test]
    fn discovery_bookmarks_never_search_beyond_an_eligible_single_parent() {
        for (conflict, empty, parents, expected) in [
            (false, true, BASE.to_owned(), vec![HEAD, BASE]),
            (false, false, BASE.to_owned(), vec![HEAD]),
            (true, true, BASE.to_owned(), vec![HEAD]),
            (
                false,
                true,
                format!("{BASE} {}", "f".repeat(40)),
                vec![HEAD],
            ),
            (false, true, String::new(), vec![HEAD]),
        ] {
            let revision =
                RecordedRevision::parse(&format!("{HEAD}\t{conflict}\t{empty}\t{parents}"))
                    .unwrap();
            let mut calls = Vec::new();
            assert!(
                select_discovery_bookmark(&revision, |sha| {
                    calls.push(sha.to_owned());
                    Ok(String::new())
                })
                .is_err()
            );
            assert_eq!(calls, expected);
        }
    }

    #[test]
    fn only_one_unconflicted_local_bookmark_is_accepted() {
        assert_eq!(
            select_bookmark("feature/topic\tfalse\n")
                .unwrap()
                .as_deref(),
            Some("feature/topic")
        );
        assert_eq!(select_bookmark("").unwrap(), None);
        for bad in [
            "\n",
            "a\ttrue\n",
            "a\tfalse\nb\tfalse\n",
            "a\tfalse\nb\ttrue\n",
            "a*\tfalse\n",
            "a\tfalse\na\tfalse\n",
            "a\tunknown\n",
            "a\n",
        ] {
            assert!(select_bookmark(bad).is_err(), "{bad:?}");
        }
        for bad in [
            "-option",
            "a..b",
            "a.lock",
            ".hidden",
            "a/.hidden",
            "a@{b",
            "a b",
            "a:b",
            "a\\b",
        ] {
            assert!(validate_bookmark(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn auto_lookup_filters_exact_sha_and_rejects_ambiguity() {
        let candidates = serde_json::from_value(json!([
            listed_json(1, BASE, "other"),
            listed_json(42, HEAD, "contributor")
        ]))
        .unwrap();
        let selected = select_pr(candidates, HEAD, &target()).unwrap();
        assert_eq!(selected.number, 42);
        assert_eq!(selected.head_repo, "contributor/project");
        let candidates = serde_json::from_value(json!([
            listed_json(42, HEAD, "one"),
            listed_json(43, HEAD, "two")
        ]))
        .unwrap();
        assert!(select_pr(candidates, HEAD, &target()).is_err());
        let candidates = serde_json::from_value(json!([listed_json(1, BASE, "other")])).unwrap();
        assert!(select_pr(candidates, HEAD, &target()).is_err());
        let candidates = serde_json::from_value(Value::Array(
            (1..=100).map(|n| listed_json(n, BASE, "other")).collect(),
        ))
        .unwrap();
        assert!(select_pr(candidates, HEAD, &target()).is_err());
    }

    #[test]
    fn maps_rest_pr_including_fork_and_authenticated_reviewer() {
        let pr = map_pr(&pull_json(), &target(), 42, "reviewer").unwrap();
        assert_eq!(
            pr,
            PullRequest {
                host: "github.com".into(),
                repo: "upstream/project".into(),
                number: 42,
                url: "https://github.com/upstream/project/pull/42".into(),
                title: "Handle café paths".into(),
                head_sha: HEAD.into(),
                base_sha: BASE.into(),
                head_repo: "contributor/project".into(),
                head_ref: "feature/topic".into(),
                author: "author".into(),
                reviewer: "reviewer".into(),
            }
        );
    }

    #[test]
    fn refuses_closed_merged_or_inconsistent_pr_responses() {
        for (pointer, replacement) in [
            ("/state", json!("closed")),
            ("/merged", json!(true)),
            ("/merged", Value::Null),
            ("/merged_at", json!("2026-01-01T00:00:00Z")),
            ("/number", json!(43)),
            (
                "/html_url",
                json!("https://other.example/upstream/project/pull/42"),
            ),
            ("/head/sha", json!("HEAD")),
            ("/base/sha", json!("--help")),
            ("/head/repo", Value::Null),
            ("/base/repo/full_name", json!("other/project")),
        ] {
            let mut value = pull_json();
            *value.pointer_mut(pointer).unwrap() = replacement;
            assert!(
                map_pr(&value, &target(), 42, "reviewer").is_err(),
                "{pointer}"
            );
        }
    }

    #[test]
    fn map_branch_pr_validates_head_and_base_refs() {
        assert!(map_branch_pr(&pull_json(), &target()).is_ok());
        for pointer in ["/head/ref", "/base/ref"] {
            let mut bad = pull_json();
            *bad.pointer_mut(pointer).unwrap() = json!("-evil");
            assert!(map_branch_pr(&bad, &target()).is_err(), "{pointer}");
        }
    }

    #[test]
    fn sha_and_blob_paths_cannot_inject_revisions_or_traverse() {
        for sha in [HEAD.to_owned(), HEAD.to_uppercase(), "a".repeat(64)] {
            assert!(validate_sha(&sha).is_ok());
        }
        for sha in [
            "HEAD",
            "main",
            "abc123",
            "--help",
            "HEAD:path",
            "HEAD^{commit}",
            &"z".repeat(40),
        ] {
            assert!(validate_sha(sha).is_err(), "{sha}");
        }
        for path in [
            "src/lib.rs",
            "a b/café.txt",
            "a:colon",
            "--option",
            "line\nbreak",
        ] {
            assert!(validate_path(path).is_ok(), "{path}");
        }
        for path in [
            "", "/abs", "../a", "a/../b", "./a", "a//b", "a/./b", "a/", "a\\b", "a\0b",
        ] {
            assert!(validate_path(path).is_err(), "{path}");
        }
    }

    #[test]
    fn maps_paginated_files_and_enforces_api_cap() {
        let files: Vec<ChangedFile> = decode_pages(br#"[[{"filename":"new.rs","status":"renamed","previous_filename":"old.rs"}],[{"filename":"binary","status":"added","patch":null}]]"#).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].previous_filename.as_deref(), Some("old.rs"));
        assert!(files[0].patch.is_none());
        assert!(files[1].patch.is_none());
        assert!(decode_pages::<Value>(br#"[{"id":1}]"#).is_err());
        assert!(decode_pages::<Value>(b"[[], []]").unwrap().is_empty());
        assert!(check_file_count(2999).is_ok());
        assert!(check_file_count(3000).is_err());
        assert!(check_file_count(3001).is_err());
    }

    #[test]
    fn pending_review_is_scoped_to_authenticated_reviewer_across_pages() {
        let reviews: Vec<Value> = decode_pages(br#"[[{"state":"PENDING","user":{"login":"other"}},{"state":"APPROVED","user":{"login":"reviewer"}}],[{"state":"PENDING","user":{"login":"Reviewer"}},{"state":"COMMENTED","user":null}]]"#).unwrap();
        assert!(has_pending_review(&reviews, "reviewer").unwrap());
        assert!(!has_pending_review(&reviews[..2], "reviewer").unwrap());
        assert!(has_pending_review(&[json!({"user": {"login": "reviewer"}})], "reviewer").is_err());
    }
}
