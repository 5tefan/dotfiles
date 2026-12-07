//! Manage a local `jj` review stack with one squashed revision per PR.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::github::Client;
use crate::jj::{jj_command, validate_change_id, validate_sha};
use crate::model::{ChangedFile, Comment, PullRequest};
use crate::selection::validate_comment;
use crate::stack::Stack;
use crate::store::{Draft, Store, draft_key};

pub const BOOKMARK_PREFIX: &str = "review/pr-";
const META_VERSION: u32 = 1;
const REVIEW_AUTHOR_EMAIL: &str = "review@zed-pr-review.local";
const MAX_PARALLEL_FILE_FETCHES: usize = 6;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ReviewStackMeta {
    pub version: u32,
    pub previous_commit: String,
    pub pr_numbers: Vec<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ReviewEntry {
    pub version: u32,
    pub bookmark: String,
    pub change_id: String,
    pub commit_id: String,
    pub parent_commit_id: String,
    pub pr: PullRequest,
    pub draft_key: String,
    pub files: Vec<ChangedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentRevision {
    pub change_id: String,
    pub commit_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewStatus {
    pub pr_number: u64,
    pub pr_url: String,
    pub expected_commit_id: String,
    pub pending_comments: usize,
    pub stale_comments: usize,
    pub submitted_state: Option<String>,
}

pub fn bookmark_name(number: u64) -> String {
    format!("{BOOKMARK_PREFIX}{number}")
}

fn reviews_dir(state: &Path) -> PathBuf {
    state.join("reviews")
}

fn entry_path(state: &Path, number: u64) -> PathBuf {
    reviews_dir(state).join(format!("pr-{number}.json"))
}

fn stack_meta_path(state: &Path) -> PathBuf {
    reviews_dir(state).join("stack.json")
}

/// Build or refresh the local `jj` review stack for the connected PR stack
/// containing `target`, then switch `@` to `target`'s review revision.
pub fn open_stack(client: &Client, target: &PullRequest, state: &Path) -> Result<ReviewEntry> {
    let stack = Stack::discover_fast(client, target)?;
    let dir = reviews_dir(state);
    fs::create_dir_all(&dir)
        .with_context(|| format!("Cannot create review stack directory {}", dir.display()))?;

    let existing_meta = load_meta(state).ok().flatten();
    let current_is_review = current_review(&client.root, state).ok().flatten().is_some();
    let previous_commit = match (&existing_meta, current_is_review) {
        (Some(meta), true)
            if !meta.previous_commit.is_empty()
                && validate_sha(&meta.previous_commit, "previous_commit").is_ok() =>
        {
            meta.previous_commit.clone()
        }
        _ => client.checkout_commit()?,
    };

    let order = stack.topological_order();
    let fetch_targets: Vec<(&PullRequest, &str)> = order
        .iter()
        .map(|entry| (&entry.pr, entry.base_ref.as_str()))
        .collect();
    client.fetch_review_stack_prs(&fetch_targets)?;

    // Phase 1: compute merge-bases and determine which review revisions can be reused.
    let mut merge_bases: HashMap<u64, String> = HashMap::with_capacity(order.len());
    let mut reused: BTreeMap<u64, ReviewEntry> = BTreeMap::new();
    let mut obsolete_changes: Vec<String> = Vec::new();
    let mut to_build: Vec<u64> = Vec::new();

    for stack_entry in &order {
        let pr = &stack_entry.pr;
        let merge_base = client.merge_base(pr)?;
        let known_parent_commit = if let Some(parent_stack_entry) = stack.parent_of(pr.number)
            && merge_base.eq_ignore_ascii_case(&parent_stack_entry.pr.head_sha)
        {
            reused
                .get(&parent_stack_entry.pr.number)
                .map(|parent_review| parent_review.commit_id.clone())
        } else {
            Some(merge_base.clone())
        };
        merge_bases.insert(pr.number, merge_base);

        let existing = load_entry(state, pr.number).ok().flatten();
        match (existing, known_parent_commit) {
            (Some(existing), Some(parent_commit_id))
                if can_reuse(&client.root, &existing, pr, &parent_commit_id)? =>
            {
                reused.insert(pr.number, existing);
            }
            (Some(existing), _) => {
                obsolete_changes.push(existing.change_id);
                to_build.push(pr.number);
            }
            (None, _) => {
                to_build.push(pr.number);
            }
        }
    }

    // Phase 2: fetch changed files in parallel (capped at MAX_PARALLEL_FILE_FETCHES)
    // for all PRs that need new review revisions.
    let mut fetched_files = fetch_files_parallel(client, &to_build)?;

    // Phase 3: build any missing review revisions in topological order and reconcile drafts.
    let mut built: BTreeMap<u64, ReviewEntry> = BTreeMap::new();
    for stack_entry in &order {
        let pr = &stack_entry.pr;
        println!("Preparing PR #{} — {}", pr.number, single_line(&pr.title));
        if let Some(existing) = reused.remove(&pr.number) {
            reconcile_draft_on_refresh(client, state, pr, &existing.files)?;
            built.insert(pr.number, existing);
            continue;
        }

        let merge_base = &merge_bases[&pr.number];
        let (parent_commit_id, behind_parent) = if let Some(parent_stack_entry) =
            stack.parent_of(pr.number)
            && let Some(parent_review) = built.get(&parent_stack_entry.pr.number)
        {
            if merge_base.eq_ignore_ascii_case(&parent_stack_entry.pr.head_sha) {
                (parent_review.commit_id.clone(), None)
            } else {
                (merge_base.clone(), Some(parent_stack_entry.pr.number))
            }
        } else {
            (merge_base.clone(), None)
        };

        let files = fetched_files
            .remove(&pr.number)
            .with_context(|| format!("Missing fetched files for PR #{}", pr.number))?;
        let bookmark = bookmark_name(pr.number);
        let (change_id, commit_id) = create_review_revision(
            &client.root,
            &parent_commit_id,
            &pr.head_sha,
            &bookmark,
            pr,
            behind_parent,
        )?;
        let entry = ReviewEntry {
            version: META_VERSION,
            bookmark,
            change_id,
            commit_id,
            parent_commit_id,
            pr: pr.clone(),
            draft_key: draft_key(pr),
            files,
        };
        write_json_atomic(&entry_path(state, pr.number), &entry)?;
        reconcile_draft_on_refresh(client, state, pr, &entry.files)?;
        built.insert(pr.number, entry);
    }

    let mut pr_numbers: BTreeSet<u64> = existing_meta
        .map(|meta| meta.pr_numbers.into_iter().collect())
        .unwrap_or_default();
    pr_numbers.extend(built.keys().copied());
    let meta = ReviewStackMeta {
        version: META_VERSION,
        previous_commit: previous_commit.clone(),
        pr_numbers: pr_numbers.into_iter().collect(),
    };
    write_json_atomic(&stack_meta_path(state), &meta)?;

    let target_entry = built
        .get(&target.number)
        .context("Target PR missing from built review stack")?
        .clone();
    edit_change(&client.root, &target_entry.change_id)?;

    // Abandon any superseded review revisions now that @ has moved to the target.
    let to_abandon: Vec<String> = obsolete_changes
        .into_iter()
        .filter(|old_change| old_change != &target_entry.change_id)
        .collect();
    if let Err(error) = abandon_changes(&client.root, &to_abandon) {
        eprintln!("Warning: could not abandon superseded review revisions: {error}");
    }

    println!(
        "Checked out {} (PR #{}).",
        target_entry.bookmark, target.number
    );
    println!("Previous work is preserved. Return with: jj edit {previous_commit}");
    println!("If that revision is immutable, use: jj new {previous_commit}");
    Ok(target_entry)
}

fn fetch_files_parallel(
    client: &Client,
    pr_numbers: &[u64],
) -> Result<HashMap<u64, Vec<ChangedFile>>> {
    if pr_numbers.is_empty() {
        return Ok(HashMap::new());
    }
    type PrFilesResult = Result<(u64, Vec<ChangedFile>)>;
    let next_index = AtomicUsize::new(0);
    let results: Mutex<Vec<PrFilesResult>> = Mutex::new(Vec::with_capacity(pr_numbers.len()));
    let workers = pr_numbers.len().min(MAX_PARALLEL_FILE_FETCHES);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let idx = next_index.fetch_add(1, Ordering::Relaxed);
                    if idx >= pr_numbers.len() {
                        break;
                    }
                    let number = pr_numbers[idx];
                    let res = client.files(number).map(|files| (number, files));
                    results.lock().unwrap().push(res);
                }
            });
        }
    });

    let mut map = HashMap::with_capacity(pr_numbers.len());
    for res in results.into_inner().unwrap() {
        let (number, files) = res?;
        map.insert(number, files);
    }
    Ok(map)
}

/// Look up the active `ReviewEntry` matching a `jj` change ID, if any.
pub fn review_entry_for_change(state: &Path, change_id: &str) -> Option<ReviewEntry> {
    load_all_entries(state)
        .into_iter()
        .find(|entry| entry.change_id == change_id)
}

/// Inspect `jj`'s `@` and return the matching `ReviewEntry` if `@` is on a review revision.
pub fn current_review(root: &Path, state: &Path) -> Result<Option<(ReviewEntry, CurrentRevision)>> {
    let entries = load_all_entries(state);
    if entries.is_empty() {
        return Ok(None);
    }
    let current = current_revision(root)?;
    let matched = entries
        .into_iter()
        .find(|entry| entry.change_id == current.change_id);
    Ok(matched.map(|entry| (entry, current)))
}

/// Tear down all local `review/pr-*` revisions and bookmarks, remove review metadata,
/// and return `@` to the saved `previous_commit`.
pub fn close_stack(root: &Path, state: &Path) -> Result<()> {
    let meta = load_meta(state).ok().flatten();
    let entries = load_all_entries(state);
    let mut errors: Vec<String> = Vec::new();

    // Move @ off the review stack before abandoning review revisions.
    if let Some(meta) = &meta
        && !meta.previous_commit.is_empty()
        && validate_sha(&meta.previous_commit, "previous_commit").is_ok()
        && commit_exists(root, &meta.previous_commit)?
    {
        if is_immutable(root, &meta.previous_commit)? {
            run_jj(
                root,
                &["new", &meta.previous_commit],
                "create a new working copy on the previous immutable commit",
            )?;
        } else {
            run_jj(
                root,
                &["edit", &meta.previous_commit],
                "return to the previous working copy",
            )?;
        }
        println!("Returned to previous work ({}).", meta.previous_commit);
    } else if current_review(root, state).ok().flatten().is_some()
        && let Err(error) = run_jj(root, &["new", "trunk()"], "leave the review stack")
    {
        errors.push(format!("Could not leave review stack via trunk(): {error}"));
    }

    let bookmarks: BTreeSet<String> = list_review_bookmarks(root).into_iter().collect();
    if !bookmarks.is_empty() {
        let mut args: Vec<&str> = Vec::with_capacity(bookmarks.len() + 2);
        args.push("bookmark");
        args.push("forget");
        args.extend(bookmarks.iter().map(String::as_str));
        if let Err(error) = run_jj(root, &args, "forget review bookmarks") {
            errors.push(format!("Could not forget review bookmarks: {error}"));
        }
    }

    let change_ids: Vec<String> = entries.iter().map(|e| e.change_id.clone()).collect();
    let mut cleaned = 0usize;
    let mut all_abandoned = true;
    if !change_ids.is_empty() {
        match abandon_changes(root, &change_ids) {
            Ok(()) => {
                for entry in &entries {
                    match fs::remove_file(entry_path(state, entry.pr.number)) {
                        Ok(()) => cleaned += 1,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            cleaned += 1;
                        }
                        Err(error) => {
                            all_abandoned = false;
                            errors.push(format!(
                                "Could not remove metadata for PR #{}: {error}",
                                entry.pr.number
                            ));
                        }
                    }
                }
            }
            Err(batch_error) => {
                all_abandoned = false;
                errors.push(format!(
                    "Could not batch-abandon review revisions ({batch_error})"
                ));
                for entry in &entries {
                    match abandon_change(root, &entry.change_id) {
                        Ok(()) => match fs::remove_file(entry_path(state, entry.pr.number)) {
                            Ok(()) => cleaned += 1,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                cleaned += 1;
                            }
                            Err(error) => errors.push(format!(
                                "Could not remove metadata for PR #{}: {error}",
                                entry.pr.number
                            )),
                        },
                        Err(error) => errors.push(format!(
                            "Could not abandon review revision for PR #{}: {error}",
                            entry.pr.number
                        )),
                    }
                }
            }
        }
    }

    if all_abandoned
        && let Err(error) = fs::remove_file(stack_meta_path(state))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        errors.push(format!("Could not remove stack metadata: {error}"));
    }

    println!(
        "Closed review stack ({cleaned} PR{} cleaned up). Drafts and receipts are preserved.",
        if cleaned == 1 { "" } else { "s" }
    );
    if !errors.is_empty() {
        bail!(
            "Review stack cleanup encountered errors:\n- {}",
            errors.join("\n- ")
        );
    }
    Ok(())
}

/// Fast, read-only status lookup keyed by `jj` `change_id`, used by `jj l`.
pub fn status_map(state: &Path) -> HashMap<String, ReviewStatus> {
    let entries = load_all_entries(state);
    let mut map = HashMap::with_capacity(entries.len());
    for entry in entries {
        let draft_file = state.join(&entry.draft_key).join("draft.json");
        let (pending_comments, stale_comments, submitted_state) = match fs::read(&draft_file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Draft>(&bytes).ok())
        {
            Some(draft) if draft.pr.same_revision(&entry.pr) => (
                draft.pending_comments().len(),
                0,
                draft.submitted.map(|receipt| receipt.state),
            ),
            Some(draft) => (0, draft.pending_comments().len(), None),
            None => (0, 0, None),
        };
        map.insert(
            entry.change_id,
            ReviewStatus {
                pr_number: entry.pr.number,
                pr_url: entry.pr.url,
                expected_commit_id: entry.commit_id,
                pending_comments,
                stale_comments,
                submitted_state,
            },
        );
    }
    map
}

fn same_branch_identity(a: &PullRequest, b: &PullRequest) -> bool {
    a.host == b.host
        && a.repo == b.repo
        && a.number == b.number
        && a.reviewer == b.reviewer
        && a.head_repo == b.head_repo
        && a.head_ref == b.head_ref
}

fn reconcile_draft_on_refresh(
    client: &Client,
    state: &Path,
    pr: &PullRequest,
    files: &[ChangedFile],
) -> Result<()> {
    reconcile_draft_on_refresh_with(state, pr, files, |sha, path| client.blob(sha, path))
}

fn reconcile_draft_on_refresh_with<F>(
    state: &Path,
    pr: &PullRequest,
    files: &[ChangedFile],
    read_blob: F,
) -> Result<()>
where
    F: Fn(&str, &str) -> Result<Vec<u8>>,
{
    let draft_file = state.join(draft_key(pr)).join("draft.json");
    if !draft_file.is_file() {
        return Ok(());
    }
    let store = Store::open(state, pr)?;
    let Some(mut draft) = store.load()? else {
        return Ok(());
    };
    if draft.attempt.is_some() {
        println!(
            "Warning: PR #{} has an uncertain submission attempt; run `zed-pr-review recover`.",
            pr.number
        );
        return Ok(());
    }
    if draft.pr.same_revision(pr) {
        return Ok(());
    }
    if let Some(receipt) = &draft.submitted {
        let _ = store.archive(&draft);
        store.clear()?;
        println!(
            "PR #{} updated; archived previous {} review.",
            pr.number, receipt.state
        );
    } else if draft.comments.is_empty() && draft.retry_history.is_empty() {
        store.clear()?;
    } else if draft.retry_history.is_empty() && same_branch_identity(&draft.pr, pr) {
        let mut blobs: HashMap<String, Option<Vec<u8>>> = HashMap::new();
        let mut valid: Vec<Comment> = Vec::with_capacity(draft.comments.len());
        let mut invalid: Vec<Comment> = Vec::new();
        for comment in &draft.comments {
            let blob = blobs
                .entry(comment.path.clone())
                .or_insert_with(|| read_blob(&pr.head_sha, &comment.path).ok());
            let still_valid = blob
                .as_deref()
                .is_some_and(|bytes| validate_comment(comment, bytes, files).is_ok());
            if still_valid {
                valid.push(comment.clone());
            } else {
                invalid.push(comment.clone());
            }
        }
        if invalid.is_empty() {
            draft.pr = pr.clone();
            store.save(&draft)?;
            let count = valid.len();
            println!(
                "PR #{} updated; kept {} unsubmitted local comment{} (content unchanged).",
                pr.number,
                count,
                if count == 1 { "" } else { "s" }
            );
        } else if !valid.is_empty() {
            let archive_path = store.archive(&draft)?;
            draft.pr = pr.clone();
            draft.comments = valid;
            store.save(&draft)?;
            let kept = draft.comments.len();
            let dropped = invalid.len();
            let dropped_locs: Vec<String> = invalid
                .iter()
                .map(|c| format!("{}:{}", c.path, c.line))
                .collect();
            println!(
                "Warning: PR #{} updated; kept {} unsubmitted comment{} on unchanged lines, archived {} invalidated comment{} ({}) to {}.",
                pr.number,
                kept,
                if kept == 1 { "" } else { "s" },
                dropped,
                if dropped == 1 { "" } else { "s" },
                dropped_locs.join(", "),
                archive_path.display()
            );
        } else {
            let count = draft.comments.len();
            println!(
                "Warning: PR #{} updated on GitHub; {} unsubmitted local comment{} from the previous revision were kept.",
                pr.number,
                count,
                if count == 1 { "" } else { "s" }
            );
        }
    } else {
        let count = draft.comments.len();
        println!(
            "Warning: PR #{} updated on GitHub; {} unsubmitted local comment{} from the previous revision were kept.",
            pr.number,
            count,
            if count == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

pub fn current_revision(root: &Path) -> Result<CurrentRevision> {
    let output = run_jj(
        root,
        &[
            "log",
            "-r",
            "@",
            "--no-graph",
            "-T",
            r#"change_id ++ "\t" ++ commit_id ++ "\n""#,
        ],
        "inspect jj @ revision",
    )?;
    parse_current_revision(&output)
}

/// Read-only `@` lookup for background polling (`--ignore-working-copy --at-operation=@`).
pub fn current_revision_readonly(root: &Path) -> Result<CurrentRevision> {
    let output = run_jj(
        root,
        &[
            "--ignore-working-copy",
            "--at-operation=@",
            "log",
            "-r",
            "@",
            "--no-graph",
            "-T",
            r#"change_id ++ "\t" ++ commit_id ++ "\n""#,
        ],
        "inspect jj @ revision",
    )?;
    parse_current_revision(&output)
}

fn parse_current_revision(output: &str) -> Result<CurrentRevision> {
    let line = output
        .lines()
        .next()
        .context("jj log -r @ produced no output")?;
    let (change_id, commit_id) = line
        .split_once('\t')
        .context("Unexpected jj log -r @ output format")?;
    Ok(CurrentRevision {
        change_id: change_id.trim().to_owned(),
        commit_id: commit_id.trim().to_owned(),
    })
}

fn create_review_revision(
    root: &Path,
    parent_commit_id: &str,
    head_sha: &str,
    bookmark: &str,
    pr: &PullRequest,
    behind_parent: Option<u64>,
) -> Result<(String, String)> {
    validate_sha(parent_commit_id, "parent commit")?;
    validate_sha(head_sha, "PR head")?;
    let before = child_change_ids(root, parent_commit_id)?;
    let author_name = format!("PR Review ({})", sanitize_author(&pr.author));
    let description = format_description(pr, behind_parent);
    let name_config = format!(
        "user.name={}",
        serde_json::to_string(&author_name).context("encode review author name")?
    );
    let email_config = format!(
        "user.email={}",
        serde_json::to_string(REVIEW_AUTHOR_EMAIL).context("encode review author email")?
    );

    run_jj(
        root,
        &[
            "--config",
            &name_config,
            "--config",
            &email_config,
            "new",
            parent_commit_id,
            "--no-edit",
            "-m",
            &description,
        ],
        "create squashed review revision",
    )?;

    let after = child_change_ids(root, parent_commit_id)?;
    let mut created: Vec<String> = after.difference(&before).cloned().collect();
    ensure!(
        created.len() == 1,
        "Expected one newly created review revision under {parent_commit_id}, found {}",
        created.len()
    );
    let change_id = created.pop().unwrap();
    validate_change_id(&change_id, "created review")?;
    let change_rev = format!("change_id(\"{change_id}\")");

    let populate = (|| -> Result<String> {
        run_jj(
            root,
            &["restore", "--from", head_sha, "--to", &change_rev],
            "populate review revision tree from PR head",
        )?;
        run_jj(
            root,
            &[
                "bookmark",
                "set",
                bookmark,
                "-r",
                &change_rev,
                "--allow-backwards",
            ],
            "point review bookmark at revision",
        )?;
        let commit_id = run_jj(
            root,
            &["log", "-r", &change_rev, "--no-graph", "-T", "commit_id"],
            "read created review commit ID",
        )?
        .trim()
        .to_owned();
        validate_sha(&commit_id, "created review commit")?;
        Ok(commit_id)
    })();

    match populate {
        Ok(commit_id) => Ok((change_id, commit_id)),
        Err(error) => {
            let _ = abandon_change(root, &change_id);
            Err(error)
        }
    }
}

fn can_reuse(
    root: &Path,
    existing: &ReviewEntry,
    pr: &PullRequest,
    parent_commit_id: &str,
) -> Result<bool> {
    if existing.version != META_VERSION
        || !existing.pr.same_revision(pr)
        || existing.parent_commit_id != parent_commit_id
        || existing.bookmark != bookmark_name(pr.number)
    {
        return Ok(false);
    }
    if validate_change_id(&existing.change_id, "existing review").is_err()
        || validate_sha(&existing.commit_id, "existing review commit").is_err()
        || validate_sha(parent_commit_id, "parent commit").is_err()
    {
        return Ok(false);
    }
    let revset = format!("change_id(\"{}\") & ::visible_heads()", existing.change_id);
    let Ok(output) = run_jj(
        root,
        &[
            "log",
            "-r",
            &revset,
            "--no-graph",
            "-T",
            r#"commit_id ++ "\t" ++ divergent ++ "\t" ++ json(local_bookmarks.map(|b| b.name())) ++ "\t" ++ json(local_bookmarks.map(|b| b.conflict())) ++ "\n""#,
        ],
        "check existing review revision",
    ) else {
        return Ok(false);
    };
    let lines: Vec<_> = output.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() != 1 {
        return Ok(false);
    }
    let fields: Vec<_> = lines[0].split('\t').collect();
    if fields.len() != 4 {
        return Ok(false);
    }
    let commit_id = fields[0].trim();
    let divergent = fields[1].trim();
    if commit_id != existing.commit_id || divergent != "false" {
        return Ok(false);
    }
    let bookmark_names: Vec<String> = serde_json::from_str(fields[2]).unwrap_or_default();
    let bookmark_conflicts: Vec<bool> = serde_json::from_str(fields[3]).unwrap_or_default();
    let has_clean_bookmark = bookmark_names.len() == bookmark_conflicts.len()
        && bookmark_names
            .iter()
            .zip(bookmark_conflicts.iter())
            .any(|(name, &conflict)| name == &existing.bookmark && !conflict);
    if !has_clean_bookmark {
        run_jj(
            root,
            &[
                "bookmark",
                "set",
                &existing.bookmark,
                "-r",
                &format!("change_id(\"{}\")", existing.change_id),
                "--allow-backwards",
            ],
            "ensure review bookmark points to existing revision",
        )?;
    }
    Ok(true)
}

fn child_change_ids(root: &Path, parent_commit_id: &str) -> Result<HashSet<String>> {
    validate_sha(parent_commit_id, "parent commit")?;
    let revset = format!("children({parent_commit_id})");
    let output = run_jj(
        root,
        &[
            "log",
            "-r",
            &revset,
            "--no-graph",
            "-T",
            r#"change_id ++ "\n""#,
        ],
        "list child revisions",
    )?;
    Ok(output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn edit_change(root: &Path, change_id: &str) -> Result<()> {
    validate_change_id(change_id, "target review")?;
    let revset = format!("change_id(\"{change_id}\")");
    run_jj(root, &["edit", &revset], "check out review revision")?;
    Ok(())
}

fn abandon_change(root: &Path, change_id: &str) -> Result<()> {
    abandon_changes(root, &[change_id.to_owned()])
}

fn abandon_changes(root: &Path, change_ids: &[String]) -> Result<()> {
    if change_ids.is_empty() {
        return Ok(());
    }
    let mut unique: Vec<&str> = Vec::with_capacity(change_ids.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(change_ids.len());
    for id in change_ids {
        validate_change_id(id, "abandoned review")?;
        if seen.insert(id.as_str()) {
            unique.push(id.as_str());
        }
    }
    let union = unique
        .iter()
        .map(|id| format!("change_id(\"{id}\")"))
        .collect::<Vec<_>>()
        .join(" | ");
    let revset = format!("({union}) & ::visible_heads()");
    let output = run_jj(
        root,
        &["log", "-r", &revset, "--no-graph", "-T", "change_id"],
        "check review revisions before abandon",
    )?;
    if output.trim().is_empty() {
        return Ok(());
    }
    run_jj(root, &["abandon", &revset], "abandon review revisions")?;
    Ok(())
}

fn commit_exists(root: &Path, commit_id: &str) -> Result<bool> {
    validate_sha(commit_id, "previous commit")?;
    let revset = format!("{commit_id} & ::visible_heads()");
    let output = jj_command(root, false)
        .args(["log", "-r", &revset, "--no-graph", "-T", "commit_id"])
        .output()
        .context("Cannot run jj to check previous commit")?;
    Ok(output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

fn is_immutable(root: &Path, commit_id: &str) -> Result<bool> {
    validate_sha(commit_id, "previous commit")?;
    let output = run_jj(
        root,
        &["log", "-r", commit_id, "--no-graph", "-T", "immutable"],
        "check if previous commit is immutable",
    )?;
    Ok(output.trim() == "true")
}

fn list_review_bookmarks(root: &Path) -> Vec<String> {
    let Ok(output) = run_jj(
        root,
        &[
            "bookmark",
            "list",
            "glob:review/pr-*",
            "-T",
            r#"name ++ "\n""#,
        ],
        "list review bookmarks",
    ) else {
        return Vec::new();
    };
    output
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with(BOOKMARK_PREFIX))
        .map(ToOwned::to_owned)
        .collect()
}

fn format_description(pr: &PullRequest, behind_parent: Option<u64>) -> String {
    let title = single_line(&pr.title);
    let suffix = match behind_parent {
        Some(parent) => format!(" [behind #{parent}]"),
        None => String::new(),
    };
    format!(
        "PR #{}: {title}{suffix}\n\n{}\nhead: {}\nbase: {}",
        pr.number, pr.url, pr.head_sha, pr.base_sha
    )
}

fn single_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn sanitize_author(author: &str) -> String {
    let cleaned: String = author
        .chars()
        .filter(|c| !c.is_control() && *c != '<' && *c != '>')
        .collect();
    if cleaned.trim().is_empty() {
        "unknown".into()
    } else {
        cleaned.trim().to_owned()
    }
}

fn validate_entry(entry: &ReviewEntry) -> Result<()> {
    validate_change_id(&entry.change_id, "review entry")?;
    validate_sha(&entry.commit_id, "review entry commit")?;
    validate_sha(&entry.parent_commit_id, "review entry parent commit")?;
    validate_sha(&entry.pr.head_sha, "PR head")?;
    validate_sha(&entry.pr.base_sha, "PR base")?;
    Ok(())
}

fn load_meta(state: &Path) -> Result<Option<ReviewStackMeta>> {
    let path = stack_meta_path(state);
    match fs::read(&path) {
        Ok(bytes) => {
            let meta: ReviewStackMeta = serde_json::from_slice(&bytes)
                .with_context(|| format!("Invalid review stack metadata at {}", path.display()))?;
            if !meta.previous_commit.is_empty() {
                validate_sha(&meta.previous_commit, "previous_commit")?;
            }
            Ok(Some(meta))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Cannot read {}", path.display())),
    }
}

pub fn load_entry(state: &Path, number: u64) -> Result<Option<ReviewEntry>> {
    let path = entry_path(state, number);
    match fs::read(&path) {
        Ok(bytes) => {
            let entry: ReviewEntry = serde_json::from_slice(&bytes)
                .with_context(|| format!("Invalid review entry at {}", path.display()))?;
            validate_entry(&entry)?;
            Ok(Some(entry))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Cannot read {}", path.display())),
    }
}

/// Load all active review entries ordered bottom-to-top by stack parent relationships
/// (`parent_commit_id` / `pr.base_sha`), breaking ties by PR number.
pub fn load_ordered_entries(state: &Path) -> Vec<ReviewEntry> {
    order_entries(load_all_entries(state))
}

fn order_entries(entries: Vec<ReviewEntry>) -> Vec<ReviewEntry> {
    if entries.len() <= 1 {
        return entries;
    }
    let by_number: BTreeMap<u64, ReviewEntry> = entries
        .into_iter()
        .map(|entry| (entry.pr.number, entry))
        .collect();
    let by_commit: HashMap<&str, u64> = by_number
        .values()
        .map(|entry| (entry.commit_id.as_str(), entry.pr.number))
        .collect();
    let by_head: HashMap<&str, u64> = by_number
        .values()
        .map(|entry| (entry.pr.head_sha.as_str(), entry.pr.number))
        .collect();

    let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut in_degree: HashMap<u64, usize> = by_number.keys().map(|&n| (n, 0)).collect();
    for entry in by_number.values() {
        let parent = by_commit
            .get(entry.parent_commit_id.as_str())
            .or_else(|| by_head.get(entry.pr.base_sha.as_str()))
            .copied()
            .filter(|&parent| parent != entry.pr.number);
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(entry.pr.number);
            *in_degree.entry(entry.pr.number).or_default() += 1;
        }
    }

    let mut ready: BTreeSet<u64> = in_degree
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(&n, _)| n)
        .collect();
    let mut ordered_numbers = Vec::with_capacity(by_number.len());
    while let Some(number) = ready.pop_first() {
        ordered_numbers.push(number);
        if let Some(kids) = children.get(&number) {
            for &kid in kids {
                if let Some(deg) = in_degree.get_mut(&kid) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(kid);
                    }
                }
            }
        }
    }
    for &number in by_number.keys() {
        if !ordered_numbers.contains(&number) {
            ordered_numbers.push(number);
        }
    }

    ordered_numbers
        .into_iter()
        .filter_map(|number| by_number.get(&number).cloned())
        .collect()
}

fn load_all_entries(state: &Path) -> Vec<ReviewEntry> {
    let dir = reviews_dir(state);
    let Ok(read_dir) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in read_dir.flatten() {
        let name = item.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("pr-") || !name.ends_with(".json") {
            continue;
        }
        if let Ok(bytes) = fs::read(item.path())
            && let Ok(entry) = serde_json::from_slice::<ReviewEntry>(&bytes)
            && validate_entry(&entry).is_ok()
        {
            entries.push(entry);
        }
    }
    entries.sort_by_key(|entry| entry.pr.number);
    entries
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("No parent directory for {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("Cannot create directory {}", parent.display()))?;
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("Cannot create temp file in {}", parent.display()))?;
    serde_json::to_writer_pretty(temp.as_file_mut(), value)?;
    temp.as_file_mut().write_all(b"\n")?;
    temp.as_file_mut().sync_all()?;
    temp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("Cannot persist {}", path.display()))?;
    Ok(())
}

fn run_jj(root: &Path, args: &[&str], action: &str) -> Result<String> {
    let output = jj_command(root, false)
        .args(args)
        .output()
        .with_context(|| format!("Cannot run jj to {action}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Failed to {action} ({}): {}", output.status, stderr.trim());
    }
    String::from_utf8(output.stdout).context("jj output was not UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Comment;
    use crate::store::{Receipt, Store};
    use tempfile::TempDir;

    fn pr(number: u64, head_sha: &str, base_sha: &str) -> PullRequest {
        PullRequest {
            host: "github.com".into(),
            repo: "owner/repo".into(),
            number,
            url: format!("https://github.com/owner/repo/pull/{number}"),
            title: format!("PR {number} title"),
            head_sha: head_sha.into(),
            base_sha: base_sha.into(),
            head_repo: "owner/repo".into(),
            head_ref: format!("feat/pr-{number}"),
            author: "alice".into(),
            reviewer: "stefan".into(),
        }
    }

    fn init_repo() -> Result<(TempDir, PathBuf)> {
        let temp = TempDir::new()?;
        let root = temp.path().join("repo");
        fs::create_dir_all(&root)?;
        run_jj(&root, &["git", "init", "--colocate"], "init jj repo")?;
        run_jj(
            &root,
            &["config", "set", "--repo", "user.name", "Stefan"],
            "set user.name",
        )?;
        run_jj(
            &root,
            &[
                "config",
                "set",
                "--repo",
                "user.email",
                "stefan@example.com",
            ],
            "set user.email",
        )?;
        fs::write(root.join("base.txt"), "base\n")?;
        run_jj(&root, &["commit", "-m", "base"], "commit base")?;
        run_jj(
            &root,
            &["bookmark", "create", "main", "-r", "@-"],
            "create main",
        )?;
        Ok((temp, root))
    }

    #[test]
    fn create_reuse_status_and_close_review_revisions_in_real_jj() -> Result<()> {
        let (_temp, root) = init_repo()?;
        let state = root.join("scratch/zed-pr-review");
        fs::create_dir_all(&state)?;

        // Create two commits for PR #101 (to verify squashing into one review revision)
        // and one commit on top for PR #102.
        let main_sha = run_jj(
            &root,
            &["log", "-r", "main", "--no-graph", "-T", "commit_id"],
            "main",
        )?
        .trim()
        .to_owned();
        fs::write(root.join("a.txt"), "one\n")?;
        run_jj(&root, &["commit", "-m", "pr101 part 1"], "commit 1")?;
        fs::write(root.join("b.txt"), "two\n")?;
        run_jj(&root, &["commit", "-m", "pr101 part 2"], "commit 2")?;
        let pr101_head = run_jj(
            &root,
            &["log", "-r", "@-", "--no-graph", "-T", "commit_id"],
            "pr101",
        )?
        .trim()
        .to_owned();

        fs::write(root.join("c.txt"), "three\n")?;
        run_jj(&root, &["commit", "-m", "pr102"], "commit 3")?;
        let pr102_head = run_jj(
            &root,
            &["log", "-r", "@-", "--no-graph", "-T", "commit_id"],
            "pr102",
        )?
        .trim()
        .to_owned();

        // Go back to a fresh working copy on main as the user's "previous work".
        run_jj(&root, &["new", "main", "-m", "my wip"], "wip")?;
        let previous_commit = run_jj(
            &root,
            &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
            "wip id",
        )?
        .trim()
        .to_owned();

        let pr101 = pr(101, &pr101_head, &main_sha);
        let pr102 = pr(102, &pr102_head, &pr101_head);

        // Build review revision 101 on top of main_sha.
        let (chg101, com101) = create_review_revision(
            &root,
            &main_sha,
            &pr101_head,
            &bookmark_name(101),
            &pr101,
            None,
        )?;
        let entry101 = ReviewEntry {
            version: META_VERSION,
            bookmark: bookmark_name(101),
            change_id: chg101.clone(),
            commit_id: com101.clone(),
            parent_commit_id: main_sha.clone(),
            pr: pr101.clone(),
            draft_key: draft_key(&pr101),
            files: vec![],
        };
        write_json_atomic(&entry_path(&state, 101), &entry101)?;

        // Build review revision 102 on top of review revision 101.
        let (chg102, com102) = create_review_revision(
            &root,
            &com101,
            &pr102_head,
            &bookmark_name(102),
            &pr102,
            None,
        )?;
        let entry102 = ReviewEntry {
            version: META_VERSION,
            bookmark: bookmark_name(102),
            change_id: chg102.clone(),
            commit_id: com102.clone(),
            parent_commit_id: com101.clone(),
            pr: pr102.clone(),
            draft_key: draft_key(&pr102),
            files: vec![],
        };
        write_json_atomic(&entry_path(&state, 102), &entry102)?;
        write_json_atomic(
            &stack_meta_path(&state),
            &ReviewStackMeta {
                version: META_VERSION,
                previous_commit: previous_commit.clone(),
                pr_numbers: vec![101, 102],
            },
        )?;

        // Reuse check succeeds when unchanged.
        assert!(can_reuse(&root, &entry101, &pr101, &main_sha)?);
        assert!(can_reuse(&root, &entry102, &pr102, &com101)?);

        // Author is distinct from user's own email so mine() excludes review commits.
        let mine_revs = run_jj(
            &root,
            &[
                "log",
                "-r",
                "mine()",
                "--no-graph",
                "-T",
                r#"change_id ++ "\n""#,
            ],
            "mine",
        )?;
        assert!(!mine_revs.contains(&chg101));
        assert!(!mine_revs.contains(&chg102));

        // Edit PR 101, verify working tree has both a.txt and b.txt (squashed) and not c.txt.
        edit_change(&root, &chg101)?;
        assert_eq!(fs::read_to_string(root.join("a.txt"))?, "one\n");
        assert_eq!(fs::read_to_string(root.join("b.txt"))?, "two\n");
        assert!(!root.join("c.txt").exists());
        let (matched, cur) = current_review(&root, &state)?.expect("should match PR 101");
        assert_eq!(matched.pr.number, 101);
        assert_eq!(cur.commit_id, com101);

        // Step forward with normal `jj edit @+` -> lands on PR 102 with c.txt!
        run_jj(&root, &["edit", "@+"], "step forward")?;
        assert_eq!(fs::read_to_string(root.join("c.txt"))?, "three\n");
        let (matched, _) = current_review(&root, &state)?.expect("should match PR 102");
        assert_eq!(matched.pr.number, 102);

        // Save a pending comment on PR 101 and an approval receipt on PR 102; verify status_map.
        let store101 = Store::open(&state, &pr101)?;
        let mut draft101 = Draft::new(pr101.clone());
        draft101.comments.push(Comment {
            path: "a.txt".into(),
            start_line: 1,
            line: 1,
            column: 1,
            selected_text: "one".into(),
            body: "looks good".into(),
            agent: false,
        });
        store101.save(&draft101)?;

        let store102 = Store::open(&state, &pr102)?;
        let mut draft102 = Draft::new(pr102.clone());
        draft102.submitted = Some(Receipt {
            id: 999,
            url: "https://github.com/owner/repo/pull/102#pullrequestreview-999".into(),
            state: "APPROVED".into(),
        });
        store102.save(&draft102)?;

        let statuses = status_map(&state);
        assert_eq!(statuses[&chg101].pending_comments, 1);
        assert_eq!(statuses[&chg101].submitted_state, None);
        assert_eq!(
            statuses[&chg102].submitted_state.as_deref(),
            Some("APPROVED")
        );

        // Close stack returns @ to previous_commit and removes bookmarks + metadata.
        close_stack(&root, &state)?;
        let now = current_revision(&root)?;
        assert_eq!(now.commit_id, previous_commit);
        assert!(list_review_bookmarks(&root).is_empty());
        assert!(load_all_entries(&state).is_empty());
        assert!(load_meta(&state)?.is_none());

        Ok(())
    }

    #[test]
    fn order_entries_sorts_bottom_to_top_even_when_pr_numbers_decrease() {
        let mut base = pr(200, "head200", "main000");
        base.base_sha = "main000".into();
        let mut child = pr(150, "head150", "head200");
        child.base_sha = "head200".into();

        let entries = vec![
            ReviewEntry {
                version: META_VERSION,
                bookmark: bookmark_name(150),
                change_id: "c150".into(),
                commit_id: "rev150".into(),
                parent_commit_id: "rev200".into(),
                pr: child,
                draft_key: "k150".into(),
                files: vec![],
            },
            ReviewEntry {
                version: META_VERSION,
                bookmark: bookmark_name(200),
                change_id: "c200".into(),
                commit_id: "rev200".into(),
                parent_commit_id: "main000".into(),
                pr: base,
                draft_key: "k200".into(),
                files: vec![],
            },
        ];
        let ordered = order_entries(entries);
        let numbers: Vec<u64> = ordered.iter().map(|e| e.pr.number).collect();
        assert_eq!(numbers, vec![200, 150]);
    }

    fn changed_file(filename: &str, patch: &str) -> ChangedFile {
        ChangedFile {
            filename: filename.into(),
            status: "modified".into(),
            previous_filename: None,
            patch: Some(patch.into()),
        }
    }

    fn sample_comment(path: &str, line: u32, selected_text: &str, body: &str) -> Comment {
        Comment {
            path: path.into(),
            start_line: line,
            line,
            column: 1,
            selected_text: selected_text.into(),
            body: body.into(),
            agent: false,
        }
    }

    fn count_archives(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with("archive-") && name.ends_with(".json"))
            })
            .count()
    }

    #[test]
    fn reconcile_keeps_all_unsubmitted_comments_when_content_is_unchanged() -> Result<()> {
        let temp = TempDir::new()?;
        let state = temp.path();
        let old_pr = pr(300, &"a".repeat(40), &"0".repeat(40));
        let new_pr = pr(300, &"b".repeat(40), &"1".repeat(40));

        let store = Store::open(state, &old_pr)?;
        let mut draft = Draft::new(old_pr);
        draft
            .comments
            .push(sample_comment("a.rs", 2, "let x = 1;", "rename x"));
        store.save(&draft)?;
        drop(store);

        let files = vec![changed_file(
            "a.rs",
            "@@ -1,2 +1,2 @@\n fn main() {\n-let x = 0;\n+let x = 1;",
        )];
        reconcile_draft_on_refresh_with(state, &new_pr, &files, |_, path| match path {
            "a.rs" => Ok(b"fn main() {\nlet x = 1;\n".to_vec()),
            _ => bail!("missing blob"),
        })?;

        let store = Store::open(state, &new_pr)?;
        let updated = store.load()?.expect("draft should remain");
        assert!(updated.pr.same_revision(&new_pr));
        assert_eq!(updated.comments.len(), 1);
        assert_eq!(updated.comments[0].body, "rename x");
        assert_eq!(count_archives(&store.directory), 0);
        Ok(())
    }

    #[test]
    fn reconcile_keeps_unchanged_comments_and_archives_invalidated_ones() -> Result<()> {
        let temp = TempDir::new()?;
        let state = temp.path();
        let old_pr = pr(301, &"a".repeat(40), &"0".repeat(40));
        let new_pr = pr(301, &"b".repeat(40), &"0".repeat(40));

        let store = Store::open(state, &old_pr)?;
        let mut draft = Draft::new(old_pr.clone());
        draft
            .comments
            .push(sample_comment("a.rs", 2, "let x = 1;", "keep me"));
        draft
            .comments
            .push(sample_comment("b.rs", 2, "let y = 1;", "stale me"));
        store.save(&draft)?;
        drop(store);

        let files = vec![
            changed_file(
                "a.rs",
                "@@ -1,2 +1,2 @@\n fn main() {\n-let x = 0;\n+let x = 1;",
            ),
            changed_file(
                "b.rs",
                "@@ -1,2 +1,2 @@\n fn helper() {\n-let y = 0;\n+let y = 2;",
            ),
        ];
        reconcile_draft_on_refresh_with(state, &new_pr, &files, |_, path| match path {
            "a.rs" => Ok(b"fn main() {\nlet x = 1;\n".to_vec()),
            "b.rs" => Ok(b"fn helper() {\nlet y = 2;\n".to_vec()),
            _ => bail!("missing blob"),
        })?;

        let store = Store::open(state, &new_pr)?;
        let updated = store.load()?.expect("draft should remain");
        assert!(updated.pr.same_revision(&new_pr));
        assert_eq!(updated.comments.len(), 1);
        assert_eq!(updated.comments[0].body, "keep me");
        assert_eq!(count_archives(&store.directory), 1);
        Ok(())
    }

    #[test]
    fn reconcile_keeps_old_draft_as_stale_when_all_comments_changed() -> Result<()> {
        let temp = TempDir::new()?;
        let state = temp.path();
        let old_pr = pr(302, &"a".repeat(40), &"0".repeat(40));
        let new_pr = pr(302, &"b".repeat(40), &"0".repeat(40));

        let store = Store::open(state, &old_pr)?;
        let mut draft = Draft::new(old_pr.clone());
        draft
            .comments
            .push(sample_comment("a.rs", 2, "let x = 1;", "changed"));
        store.save(&draft)?;
        drop(store);

        let files = vec![changed_file(
            "a.rs",
            "@@ -1,2 +1,2 @@\n fn main() {\n-let x = 0;\n+let x = 99;",
        )];
        reconcile_draft_on_refresh_with(state, &new_pr, &files, |_, path| match path {
            "a.rs" => Ok(b"fn main() {\nlet x = 99;\n".to_vec()),
            _ => bail!("missing blob"),
        })?;

        let store = Store::open(state, &new_pr)?;
        let kept = store.load()?.expect("old draft should remain");
        assert!(kept.pr.same_revision(&old_pr));
        assert_eq!(kept.comments.len(), 1);
        assert_eq!(count_archives(&store.directory), 0);
        Ok(())
    }

    #[test]
    fn reconcile_does_not_carry_over_draft_with_retry_history() -> Result<()> {
        let temp = TempDir::new()?;
        let state = temp.path();
        let old_pr = pr(303, &"a".repeat(40), &"0".repeat(40));
        let new_pr = pr(303, &"b".repeat(40), &"0".repeat(40));

        let store = Store::open(state, &old_pr)?;
        let mut draft = Draft::new(old_pr.clone());
        draft
            .comments
            .push(sample_comment("a.rs", 2, "let x = 1;", "retry"));
        draft.retry_history.push(crate::store::Attempt {
            payload: serde_json::json!({}),
            previous_review_ids: vec![],
        });
        store.save(&draft)?;
        drop(store);

        let files = vec![changed_file(
            "a.rs",
            "@@ -1,2 +1,2 @@\n fn main() {\n-let x = 0;\n+let x = 1;",
        )];
        reconcile_draft_on_refresh_with(state, &new_pr, &files, |_, path| match path {
            "a.rs" => Ok(b"fn main() {\nlet x = 1;\n".to_vec()),
            _ => bail!("missing blob"),
        })?;

        let store = Store::open(state, &new_pr)?;
        let kept = store.load()?.expect("old draft should remain");
        assert!(kept.pr.same_revision(&old_pr));
        assert_eq!(kept.comments.len(), 1);
        assert_eq!(kept.retry_history.len(), 1);
        Ok(())
    }
}
