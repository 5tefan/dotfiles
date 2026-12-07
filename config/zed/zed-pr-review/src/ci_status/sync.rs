//! GitHub Actions log filtering, Markdown formatting, read-only jj workspace
//! discovery, and atomic `scratch/CI_ISSUES.md` workspace synchronization.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tempfile::NamedTempFile;

use crate::github::{self, Client};
use crate::jj::{is_valid_sha, jj_readonly};

use super::{CheckInfo, CheckOutcome, CiBadge, CommitCiState};

const MAX_LOG_LINES: usize = 200;
const MAX_LOG_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilteredLog {
    pub command: Option<String>,
    pub output: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailingCheckReport {
    pub name: String,
    pub date: String,
    pub run_id: String,
    pub commit_sha: String,
    pub command: String,
    pub output: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct WorkspaceInfo {
    pub name: String,
    pub commit_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SyncFingerprint {
    Passing(String),
    Failing {
        commit_sha: String,
        checks: Vec<(String, Option<u64>, Option<String>)>,
    },
}

// ────────────────── Job Log Filtering & Markdown Formatting ──────────────────

pub fn extract_job_id_from_url(url: &str) -> Option<u64> {
    let marker = "/job/";
    let idx = url.find(marker)?;
    let rest = &url[idx + marker.len()..];
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    rest[..digits_len].parse().ok()
}

pub fn strip_iso8601_prefix(line: &str) -> &str {
    let bytes = line.as_bytes();
    // Minimum prefix: YYYY-MM-DDTHH:MM:SSZ (20 bytes)
    if bytes.len() < 20 {
        return line;
    }
    let valid_date = bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && bytes[10] == b'T'
        && bytes[11..13].iter().all(u8::is_ascii_digit)
        && bytes[13] == b':'
        && bytes[14..16].iter().all(u8::is_ascii_digit)
        && bytes[16] == b':'
        && bytes[17..19].iter().all(u8::is_ascii_digit);
    if !valid_date {
        return line;
    }
    let mut pos = 19;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == frac_start {
            return line;
        }
    }
    if bytes.get(pos) != Some(&b'Z') {
        return line;
    }
    pos += 1;
    while matches!(bytes.get(pos), Some(b' ' | b'\t')) {
        pos += 1;
    }
    &line[pos..]
}

fn extract_group_command(line: &str) -> Option<String> {
    let idx = line.find("##[group]")?;
    let label = line[idx + "##[group]".len()..].trim();
    if label.is_empty() {
        return None;
    }
    let cmd = label.strip_prefix("Run ").unwrap_or(label).trim();
    (!cmd.is_empty()).then(|| cmd.to_owned())
}

pub fn filter_job_logs(raw_logs: &str) -> FilteredLog {
    let lines: Vec<&str> = raw_logs
        .lines()
        .map(|l| strip_iso8601_prefix(l.trim_end_matches('\r')))
        .collect();

    let (command, selected): (Option<String>, Vec<&str>) =
        if let Some(err_idx) = lines.iter().rposition(|l| l.contains("##[error]")) {
            if let Some(endgroup_idx) = lines[..err_idx]
                .iter()
                .rposition(|l| l.contains("##[endgroup]"))
            {
                let cmd = lines[..endgroup_idx]
                    .iter()
                    .rposition(|l| l.contains("##[group]"))
                    .and_then(|g_idx| extract_group_command(lines[g_idx]));
                let section: Vec<&str> = lines[endgroup_idx + 1..=err_idx]
                    .iter()
                    .copied()
                    .filter(|l| !l.trim().is_empty())
                    .collect();
                (cmd, section)
            } else {
                let section: Vec<&str> = lines[..=err_idx]
                    .iter()
                    .copied()
                    .filter(|l| !l.trim().is_empty())
                    .collect();
                (None, section)
            }
        } else if let Some(endgroup_idx) = lines.iter().rposition(|l| l.contains("##[endgroup]")) {
            let cmd = lines[..endgroup_idx]
                .iter()
                .rposition(|l| l.contains("##[group]"))
                .and_then(|g_idx| extract_group_command(lines[g_idx]));
            let section: Vec<&str> = lines[endgroup_idx + 1..]
                .iter()
                .copied()
                .filter(|l| !l.trim().is_empty())
                .collect();
            (cmd, section)
        } else {
            let section: Vec<&str> = lines
                .iter()
                .copied()
                .filter(|l| !l.trim().is_empty())
                .collect();
            (None, section)
        };

    let output = cap_log_output(&selected);
    FilteredLog { command, output }
}

fn cap_log_output(lines: &[&str]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let min_start = lines.len().saturating_sub(MAX_LOG_LINES);
    let mut start = lines.len() - 1;
    let mut total_bytes = lines[start].len();
    while start > min_start {
        let next_len = lines[start - 1].len() + 1;
        if total_bytes + next_len > MAX_LOG_BYTES {
            break;
        }
        start -= 1;
        total_bytes += next_len;
    }
    let mut joined = lines[start..].join("\n");
    if joined.len() > MAX_LOG_BYTES {
        let mut cut = joined.len() - MAX_LOG_BYTES;
        while !joined.is_char_boundary(cut) {
            cut += 1;
        }
        joined = format!("... (truncated)\n{}", &joined[cut..]);
    } else if start > 0 {
        joined = format!("... (truncated)\n{joined}");
    }
    joined
}

fn code_fence_for(content: &str) -> String {
    let mut max_run = 2usize;
    let mut current = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            current += 1;
            max_run = max_run.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat(max_run + 1)
}

pub fn format_ci_issues_md(reports: &[FailingCheckReport]) -> String {
    let mut out = String::from("# CI Status\n");
    for report in reports {
        let fence = code_fence_for(&report.output);
        out.push_str(&format!(
            "\n## {}\n\nDate: {}\nRun ID: {}\nCommit SHA: {}\n\nCommand: `{}`\n\nRelevant failing output:\n\n{}text\n{}\n{}\n",
            report.name,
            report.date,
            report.run_id,
            report.commit_sha,
            report.command.replace('`', "'"),
            fence,
            report.output,
            fence,
        ));
    }
    out
}

pub fn format_ci_passing_md(commit_sha: &str) -> String {
    format!("# CI Status\n\nAll checks passing for commit {commit_sha}.\n")
}

// ────────────────── Read-Only jj Helpers & Workspace Sync ──────────────────

pub(super) fn list_remote_bookmark_commits(root: &Path) -> Result<BTreeSet<String>> {
    let template = r#"if(remote && remote != "git" && present && normal_target, normal_target.commit_id() ++ "\n")"#;
    let output = jj_readonly(root)
        .args(["bookmark", "list", "--all-remotes", "-T", template])
        .output()
        .context("Cannot list remote jj bookmarks")?;
    if !output.status.success() {
        bail!("jj bookmark list failed");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|s| is_valid_sha(s))
        .map(str::to_owned)
        .collect())
}

pub fn parse_workspace_list(stdout: &str) -> Vec<WorkspaceInfo> {
    stdout
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let info: WorkspaceInfo = serde_json::from_str(trimmed).ok()?;
            (info.name != "default").then_some(info)
        })
        .collect()
}

fn list_non_default_workspaces(root: &Path) -> Result<Vec<WorkspaceInfo>> {
    let template = r#"json({"name" => name(), "commit_id" => target().commit_id()}) ++ "\n""#;
    let output = jj_readonly(root)
        .args(["workspace", "list", "-T", template])
        .output()
        .context("Cannot list jj workspaces")?;
    if !output.status.success() {
        bail!("jj workspace list failed");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(parse_workspace_list(&text))
}

fn find_nearest_remote_ancestor_commit(root: &Path, commit_id: &str) -> Option<String> {
    if !is_valid_sha(commit_id) {
        return None;
    }
    let revset = format!("::({commit_id}) & remote_bookmarks()");
    let output = jj_readonly(root)
        .args([
            "log",
            "--no-graph",
            "-n",
            "1",
            "-r",
            &revset,
            "-T",
            "commit_id ++ \"\\n\"",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    is_valid_sha(&sha).then_some(sha)
}

/// Validate and resolve `<repo_root>/.workspaces/<name>`.
/// Refuses path traversal, symlinks, and missing directories.
pub fn resolve_workspace_dir(repo_root: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name == "default" {
        return None;
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => return None,
    }
    let workspaces_root = repo_root.join(".workspaces");
    let root_meta = fs::symlink_metadata(&workspaces_root).ok()?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return None;
    }
    let ws_dir = workspaces_root.join(name);
    let ws_meta = fs::symlink_metadata(&ws_dir).ok()?;
    if ws_meta.file_type().is_symlink() || !ws_meta.is_dir() {
        return None;
    }
    let canon_root = fs::canonicalize(&workspaces_root).ok()?;
    let canon_ws = fs::canonicalize(&ws_dir).ok()?;
    if !canon_ws.starts_with(&canon_root) || canon_ws == canon_root {
        return None;
    }
    Some(canon_ws)
}

/// Atomically write `content` to `<ws_dir>/scratch/CI_ISSUES.md` if it differs
/// from the existing content. Refuses symlinked `scratch/` or `CI_ISSUES.md`.
/// When `only_if_exists` is true, skips creating `scratch/` or `CI_ISSUES.md`
/// if `CI_ISSUES.md` does not already exist.
pub fn write_ci_issues_atomic(ws_dir: &Path, content: &str, only_if_exists: bool) -> Result<bool> {
    let scratch_dir = ws_dir.join("scratch");
    match fs::symlink_metadata(&scratch_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                bail!("Refusing non-directory or symlinked scratch directory");
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if only_if_exists {
                return Ok(false);
            }
            fs::create_dir(&scratch_dir).context("Cannot create workspace scratch directory")?;
        }
        Err(err) => return Err(err).context("Cannot inspect workspace scratch directory"),
    }

    let target = scratch_dir.join("CI_ISSUES.md");
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                bail!("Refusing non-file or symlinked CI_ISSUES.md");
            }
            if let Ok(existing) = fs::read_to_string(&target)
                && existing == content
            {
                return Ok(false);
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if only_if_exists {
                return Ok(false);
            }
        }
        Err(err) => return Err(err).context("Cannot inspect CI_ISSUES.md"),
    }

    let mut temp =
        NamedTempFile::new_in(&scratch_dir).context("Cannot create temporary CI_ISSUES.md")?;
    temp.write_all(content.as_bytes())
        .context("Cannot write temporary CI_ISSUES.md")?;
    temp.flush()
        .context("Cannot flush temporary CI_ISSUES.md")?;
    temp.persist(&target)
        .map_err(|e| e.error)
        .context("Cannot persist CI_ISSUES.md")?;
    Ok(true)
}

pub(super) fn sync_all_workspaces(
    root: &Path,
    client: &Client,
    remote_shas: &BTreeSet<String>,
    badge_cache: &HashMap<String, CommitCiState>,
    synced_workspaces: &mut HashMap<String, SyncFingerprint>,
) {
    let Ok(workspaces) = list_non_default_workspaces(root) else {
        return;
    };
    if workspaces.is_empty() {
        return;
    }

    let mut fetched_logs: BTreeMap<u64, FilteredLog> = BTreeMap::new();

    for ws in workspaces {
        let Some(ws_dir) = resolve_workspace_dir(root, &ws.name) else {
            continue;
        };
        let target_sha = if remote_shas.contains(&ws.commit_id) {
            Some(ws.commit_id.clone())
        } else {
            find_nearest_remote_ancestor_commit(root, &ws.commit_id)
        };
        let Some(commit_sha) = target_sha else {
            continue;
        };
        let Some(ci_state) = badge_cache.get(commit_sha.as_str()).cloned() else {
            continue;
        };

        let failing_checks: Vec<&CheckInfo> = ci_state
            .checks
            .iter()
            .filter(|c| c.outcome == CheckOutcome::Failing)
            .collect();

        if !failing_checks.is_empty() {
            let fingerprint = SyncFingerprint::Failing {
                commit_sha: commit_sha.clone(),
                checks: failing_checks
                    .iter()
                    .map(|c| (c.name.clone(), c.job_id, c.timestamp.clone()))
                    .collect(),
            };
            if synced_workspaces.get(&ws.name) == Some(&fingerprint) {
                continue;
            }

            let mut all_logs_fetched = true;
            let mut reports = Vec::with_capacity(failing_checks.len());
            for check in failing_checks {
                let filtered = match check.job_id {
                    Some(job_id) => {
                        let log = if let Some(cached) = fetched_logs.get(&job_id) {
                            Some(cached.clone())
                        } else {
                            let endpoint =
                                format!("repos/{}/actions/jobs/{job_id}/logs", client.repo);
                            github::with_background_deadlines(|| client.get_text(&endpoint))
                                .ok()
                                .map(|raw| {
                                    let parsed = filter_job_logs(&raw);
                                    fetched_logs.insert(job_id, parsed.clone());
                                    parsed
                                })
                        };
                        if log.is_none() {
                            all_logs_fetched = false;
                        }
                        log
                    }
                    None => None,
                };

                let (command, output) = match filtered {
                    Some(log) => (
                        log.command
                            .or_else(|| check.details_url.clone())
                            .unwrap_or_else(|| check.name.clone()),
                        if log.output.is_empty() {
                            String::from("(no failure output captured)")
                        } else {
                            log.output
                        },
                    ),
                    None => (
                        check
                            .details_url
                            .clone()
                            .unwrap_or_else(|| check.name.clone()),
                        String::from("(job logs unavailable)"),
                    ),
                };

                reports.push(FailingCheckReport {
                    name: check.name.clone(),
                    date: check
                        .timestamp
                        .clone()
                        .unwrap_or_else(|| String::from("unknown")),
                    run_id: check
                        .job_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| String::from("unknown")),
                    commit_sha: commit_sha.clone(),
                    command,
                    output,
                });
            }

            let markdown = format_ci_issues_md(&reports);
            if write_ci_issues_atomic(&ws_dir, &markdown, false).is_ok() && all_logs_fetched {
                synced_workspaces.insert(ws.name, fingerprint);
            }
        } else if ci_state.badge == Some(CiBadge::Passing) {
            let fingerprint = SyncFingerprint::Passing(commit_sha.clone());
            if synced_workspaces.get(&ws.name) == Some(&fingerprint) {
                continue;
            }
            let markdown = format_ci_passing_md(&commit_sha);
            if write_ci_issues_atomic(&ws_dir, &markdown, true).is_ok() {
                synced_workspaces.insert(ws.name, fingerprint);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_id_extraction_and_log_filtering() {
        assert_eq!(
            extract_job_id_from_url("https://github.com/org/repo/actions/runs/123/job/987654321"),
            Some(987654321)
        );
        assert_eq!(
            extract_job_id_from_url("https://github.com/org/repo/actions/runs/123"),
            None
        );

        let raw = "\
2026-11-25T12:00:00.1234567Z ##[group]Run cargo test --workspace\r\n\
2026-11-25T12:00:00.1234568Z cargo test --workspace\r\n\
2026-11-25T12:00:00.1234569Z ##[endgroup]\r\n\
2026-11-25T12:00:01.0000000Z running 3 tests\r\n\
2026-11-25T12:00:01.2000000Z test alpha ... FAILED\r\n\
2026-11-25T12:00:01.3000000Z ##[error]Process completed with exit code 101.\r\n\
2026-11-25T12:00:02.0000000Z ##[group]Post job cleanup\r\n\
2026-11-25T12:00:02.1000000Z Cleaning up\r\n\
2026-11-25T12:00:02.2000000Z ##[endgroup]\r\n";

        let filtered = filter_job_logs(raw);
        assert_eq!(filtered.command.as_deref(), Some("cargo test --workspace"));
        assert!(filtered.output.contains("test alpha ... FAILED"));
        assert!(!filtered.output.contains("2026-11-25T"));
        assert!(!filtered.output.contains("Cleaning up"));
    }

    #[test]
    fn markdown_formatting_and_idempotent_workspace_sync() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join(".workspaces/agent1");
        fs::create_dir_all(&ws).unwrap();

        let report = FailingCheckReport {
            name: "unit-tests".into(),
            date: "2026-11-25T12:00:01Z".into(),
            run_id: "987654321".into(),
            commit_sha: "c".repeat(40),
            command: "cargo test".into(),
            output: "test alpha ... FAILED".into(),
        };
        let md = format_ci_issues_md(&[report]);
        assert!(md.contains("# CI Status"));
        assert!(md.contains("## unit-tests"));
        assert!(md.contains("Date: 2026-11-25T12:00:01Z"));
        assert!(md.contains("Run ID: 987654321"));
        assert!(md.contains("Command: `cargo test`"));
        assert!(md.contains("```text\ntest alpha ... FAILED\n```"));

        // First write creates scratch/CI_ISSUES.md.
        assert!(write_ci_issues_atomic(&ws, &md, false).unwrap());
        // Identical content is a no-op.
        assert!(!write_ci_issues_atomic(&ws, &md, false).unwrap());

        // Recovery to passing updates the file.
        let passing = format_ci_passing_md(&"d".repeat(40));
        assert!(write_ci_issues_atomic(&ws, &passing, true).unwrap());
        let on_disk = fs::read_to_string(ws.join("scratch/CI_ISSUES.md")).unwrap();
        assert_eq!(on_disk, passing);

        // Passing state on a clean workspace with no prior CI_ISSUES.md does nothing.
        let ws2 = dir.path().join(".workspaces/agent2");
        fs::create_dir_all(&ws2).unwrap();
        assert!(!write_ci_issues_atomic(&ws2, &passing, true).unwrap());
        assert!(!ws2.join("scratch/CI_ISSUES.md").exists());
    }

    #[test]
    fn non_default_workspace_detection_and_path_safety() {
        let listing = "\
{\"name\":\"default\",\"commit_id\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}\n\
{\"name\":\"fix-ci\",\"commit_id\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"}\n";
        let workspaces = parse_workspace_list(listing);
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].name, "fix-ci");

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".workspaces/fix-ci")).unwrap();

        // Valid workspace resolves inside .workspaces/.
        assert!(resolve_workspace_dir(root, "fix-ci").is_some());
        // Rejects default, missing, empty, and traversal names.
        assert!(resolve_workspace_dir(root, "default").is_none());
        assert!(resolve_workspace_dir(root, "missing").is_none());
        assert!(resolve_workspace_dir(root, "").is_none());
        assert!(resolve_workspace_dir(root, "../escape").is_none());
        assert!(resolve_workspace_dir(root, "a/b").is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = tempfile::tempdir().unwrap();
            symlink(outside.path(), root.join(".workspaces/linked")).unwrap();
            assert!(resolve_workspace_dir(root, "linked").is_none());

            // Also reject symlinked CI_ISSUES.md inside a valid workspace.
            let scratch = root.join(".workspaces/fix-ci/scratch");
            fs::create_dir_all(&scratch).unwrap();
            let target = outside.path().join("victim.md");
            fs::write(&target, "keep").unwrap();
            symlink(&target, scratch.join("CI_ISSUES.md")).unwrap();
            assert!(
                write_ci_issues_atomic(&root.join(".workspaces/fix-ci"), "overwrite", false)
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        }
    }
}
