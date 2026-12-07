use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::github::Client;
use crate::message::{review_summary, review_template, trim_blank_edges};
use crate::model::{Comment, PullRequest};
use crate::review_stack::ReviewEntry;
use crate::selection::validate_comment;
use crate::store::{Attempt, Draft, Receipt, Store};

pub struct SubmitOptions<'a> {
    pub current: &'a PullRequest,
    pub review_entry: Option<&'a ReviewEntry>,
    pub event: &'a str,
    pub prompt_for_message: bool,
}

enum ReconcileOutcome {
    Matched(Receipt),
    NoNewReviews,
    UnmatchedNewReviews(Vec<u64>),
}

fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

fn fresh(client: &Client, draft: &Draft, review_entry: Option<&ReviewEntry>) -> Result<()> {
    // For review-stack entries, @ was captured and verified at invocation time so the
    // user can safely move the workspace while editing a summary or waiting on GitHub.
    // Non-review checkouts still re-verify the working copy.
    if review_entry.is_none() {
        client.ensure_checkout(&draft.pr)?;
    }
    let current = client.read_pr(draft.pr.number)?;
    draft.check_revision(&current)
}

pub fn submit(
    client: &Client,
    store: &Store,
    draft: &mut Draft,
    options: &SubmitOptions<'_>,
    mut edit_message: impl FnMut(&Store, &str, &str) -> Result<String>,
) -> Result<()> {
    draft.editable()?;
    if draft.submitted.is_none() && reconcile_retry_history(client, store, draft, None)? {
        return Ok(());
    }
    let legacy_archive = if draft.submitted.is_some() && !draft.comments.is_empty() {
        Some(draft.clone())
    } else {
        None
    };
    draft.prepare_for_review(options.current)?;
    ensure!(
        options.event == "COMMENT"
            || !options
                .current
                .author
                .eq_ignore_ascii_case(&options.current.reviewer),
        "GitHub does not allow approving or requesting changes on your own PR"
    );
    ensure!(
        !client.pending_review(draft.pr.number)?,
        "You already have a pending review on GitHub. Submit or discard it there first; this tool will not alter it"
    );
    let mut blob_cache: HashMap<String, Vec<u8>> = HashMap::new();
    let trimmed_message = if options.prompt_for_message {
        println!(
            "Decision: {}; {} inline comments. Save and close the message tab to submit. A blank message aborts.",
            options.event,
            draft.comments.len()
        );
        let template = review_template(&draft.comments, |path| {
            if let Some(blob) = blob_cache.get(path) {
                return Ok(blob.clone());
            }
            let blob = client.blob(&draft.pr.head_sha, path)?;
            blob_cache.insert(path.to_owned(), blob.clone());
            Ok(blob)
        })?;
        let message = trim_blank_edges(&review_summary(&edit_message(store, &template, "review")?));
        if message.is_empty() {
            println!("Blank review message: aborted. All comments kept; nothing published.");
            return Ok(());
        }
        message
    } else {
        ensure!(
            options.event == "APPROVE" || !draft.comments.is_empty(),
            "Cannot submit a {} review with no summary message and no inline comments",
            options.event
        );
        println!(
            "Decision: {}; {} inline comments; no summary message.",
            options.event,
            draft.comments.len()
        );
        String::new()
    };
    let files = client.files(draft.pr.number)?;
    for (index, comment) in draft.comments.iter().enumerate() {
        let blob = match blob_cache.entry(comment.path.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(client.blob(&draft.pr.head_sha, &comment.path)?),
        };
        validate_comment(comment, blob, &files).with_context(|| {
            format!(
                "Comment {} is no longer valid; nothing was submitted",
                index + 1
            )
        })?;
    }
    if options.prompt_for_message {
        ensure!(
            !client.pending_review(draft.pr.number)?,
            "A pending review appeared on GitHub while editing. Nothing submitted"
        );
    }
    let reviews = client.reviews(draft.pr.number)?;
    let previous_review_ids = reviews
        .iter()
        .map(|review| {
            review["id"]
                .as_u64()
                .context("Review response is missing its ID")
        })
        .collect::<Result<Vec<_>>>()?;
    // A previously uncertain POST may have become visible while the editor was open.
    if reconcile_retry_history(client, store, draft, Some(&reviews))? {
        return Ok(());
    }
    // Read the head/base as late as possible; GitHub has no atomic expected-head condition.
    fresh(client, draft, options.review_entry)?;
    let comments = draft
        .comments
        .iter()
        .map(Comment::api_value)
        .collect::<Result<Vec<_>>>()?;
    let payload = json!({
        "commit_id": draft.pr.head_sha,
        "event": options.event,
        "body": trimmed_message,
        "comments": comments
    });
    if let Some(old) = legacy_archive {
        let _ = store.archive(&old);
    }
    draft.attempt = Some(Attempt {
        payload: payload.clone(),
        previous_review_ids,
    });
    store.save(draft)?;
    let response = client
        .submit(&draft.pr, &payload)
        .context("Draft and submission attempt preserved. Run recover; do not blindly retry")?;
    let receipt = verify_receipt(&response, &draft.pr, &payload)?;
    let comment_count = draft.comments.len();
    draft.record_submitted(store, receipt).context(
        "GitHub accepted the review, but saving the receipt failed. Run recover before retrying",
    )?;
    let receipt = draft
        .submitted
        .as_ref()
        .context("Missing submission receipt")?;
    println!(
        "Submitted {} with {} comments: {}",
        receipt.state, comment_count, receipt.url
    );
    match client.read_pr(draft.pr.number) {
        Ok(after) if !draft.pr.same_revision(&after) => eprintln!(
            "Warning: the PR changed during submission. The review targets {}. Check GitHub before relying on this decision.",
            draft.pr.head_sha
        ),
        Err(_) => eprintln!(
            "Warning: could not recheck the PR after submission. The review above was submitted; do not retry it."
        ),
        _ => {}
    }
    Ok(())
}

fn verify_receipt(value: &Value, pr: &PullRequest, payload: &Value) -> Result<Receipt> {
    ensure!(
        review_matches(value, pr, payload),
        "GitHub returned an unexpected review. Outcome is uncertain; run recover before retrying"
    );
    let id = value["id"]
        .as_u64()
        .filter(|id| *id > 0)
        .context("Review response has no valid ID; run recover")?;
    Ok(Receipt {
        id,
        url: value["html_url"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}#pullrequestreview-{id}", pr.url)),
        state: value["state"]
            .as_str()
            .context("Missing review state")?
            .to_owned(),
    })
}

fn review_matches(value: &Value, pr: &PullRequest, payload: &Value) -> bool {
    let state = match payload["event"].as_str() {
        Some("COMMENT") => "COMMENTED",
        Some("APPROVE") => "APPROVED",
        Some("REQUEST_CHANGES") => "CHANGES_REQUESTED",
        _ => return false,
    };
    let actual_body = normalize_newlines(value["body"].as_str().unwrap_or(""));
    let expected_body = normalize_newlines(payload["body"].as_str().unwrap_or(""));
    let body_matches =
        (value["body"].is_string() || value["body"].is_null()) && actual_body == expected_body;
    (value["state"] == state || (state != "COMMENTED" && value["state"] == "DISMISSED"))
        && value["commit_id"] == pr.head_sha
        && body_matches
        && value["user"]["login"]
            .as_str()
            .is_some_and(|login| login.eq_ignore_ascii_case(&pr.reviewer))
}

fn comments_match(actual: &[Value], payload: &Value) -> bool {
    let Some(expected) = payload["comments"].as_array() else {
        return false;
    };
    if actual.len() != expected.len() {
        return false;
    }
    let mut unmatched: Vec<_> = actual.iter().collect();
    for wanted in expected {
        let Some(index) = unmatched.iter().position(|got| {
            let body_matches = match (got["body"].as_str(), wanted["body"].as_str()) {
                (Some(got_body), Some(wanted_body)) => {
                    normalize_newlines(got_body) == normalize_newlines(wanted_body)
                }
                _ => got["body"] == wanted["body"],
            };
            ["path", "side", "start_side"]
                .iter()
                .all(|key| got[*key] == wanted[*key])
                && body_matches
                && got["original_commit_id"] == payload["commit_id"]
                && got["original_line"] == wanted["line"]
                && got["original_start_line"] == wanted["start_line"]
        }) else {
            return false;
        };
        unmatched.remove(index);
    }
    true
}

/// Keep the original baselines across retries so a delayed POST cannot be mistaken
/// for a review that predates our submission. Current comment coordinates may move.
fn reconcile(
    client: &Client,
    draft: &Draft,
    prefetched_reviews: Option<&[Value]>,
) -> Result<ReconcileOutcome> {
    client.authenticated_reviewer()?;
    let attempts: Vec<_> = draft
        .retry_history
        .iter()
        .chain(draft.attempt.iter())
        .collect();
    ensure!(!attempts.is_empty(), "No uncertain submission to recover");
    let owned_reviews;
    let reviews = match prefetched_reviews {
        Some(reviews) => reviews,
        None => {
            owned_reviews = client.reviews(draft.pr.number)?;
            &owned_reviews
        }
    };
    let mut matches = vec![];
    let mut unmatched_new_ids = vec![];
    let mut comment_cache: HashMap<u64, Vec<Value>> = HashMap::new();
    for review in reviews {
        let id = review["id"]
            .as_u64()
            .filter(|id| *id > 0)
            .context("Review response is missing its ID; recovery remains blocked")?;
        if !review["user"]["login"]
            .as_str()
            .is_some_and(|login| login.eq_ignore_ascii_case(&draft.pr.reviewer))
        {
            continue;
        }
        let mut saw_new_for_attempt = false;
        let mut matched_review = false;
        for attempt in &attempts {
            if attempt.previous_review_ids.contains(&id) {
                continue;
            }
            saw_new_for_attempt = true;
            if review_matches(review, &draft.pr, &attempt.payload) {
                let review_comments = match comment_cache.entry(id) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        entry.insert(client.review_comments(draft.pr.number, id)?)
                    }
                };
                if comments_match(review_comments, &attempt.payload) {
                    matches.push(verify_receipt(review, &draft.pr, &attempt.payload)?);
                    matched_review = true;
                    break;
                }
            }
        }
        if saw_new_for_attempt && !matched_review && !unmatched_new_ids.contains(&id) {
            unmatched_new_ids.push(id);
        }
    }
    ensure!(
        matches.len() <= 1,
        "Multiple matching reviews found. Inspect GitHub; draft kept locked against another submission"
    );
    if let Some(receipt) = matches.pop() {
        return Ok(ReconcileOutcome::Matched(receipt));
    }
    if !unmatched_new_ids.is_empty() {
        return Ok(ReconcileOutcome::UnmatchedNewReviews(unmatched_new_ids));
    }
    Ok(ReconcileOutcome::NoNewReviews)
}

fn record_recovery(store: &Store, draft: &mut Draft, receipt: Receipt) -> Result<()> {
    println!(
        "Recovered submitted review: {} — {}",
        receipt.state, receipt.url
    );
    draft.record_submitted(store, receipt)
}

fn reconcile_retry_history(
    client: &Client,
    store: &Store,
    draft: &mut Draft,
    prefetched_reviews: Option<&[Value]>,
) -> Result<bool> {
    if draft.retry_history.is_empty() {
        return Ok(false);
    }
    match reconcile(client, draft, prefetched_reviews)? {
        ReconcileOutcome::Matched(receipt) => {
            record_recovery(store, draft, receipt)?;
            Ok(true)
        }
        ReconcileOutcome::NoNewReviews => Ok(false),
        ReconcileOutcome::UnmatchedNewReviews(_) => {
            bail!(
                "New reviews exist, but none exactly match this attempt. Inspect GitHub; run recover --retry to acknowledge them if they are unrelated"
            );
        }
    }
}

fn acknowledge_review_ids(draft: &mut Draft, ids: &[u64]) {
    for attempt in draft
        .retry_history
        .iter_mut()
        .chain(draft.attempt.iter_mut())
    {
        for &id in ids {
            if !attempt.previous_review_ids.contains(&id) {
                attempt.previous_review_ids.push(id);
            }
        }
    }
}

pub fn recover(
    client: &Client,
    store: &Store,
    draft: &mut Draft,
    retry: bool,
    mut confirm: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    if let Some(receipt) = &draft.submitted {
        println!("Already submitted: {} — {}", receipt.state, receipt.url);
        return Ok(());
    }
    match reconcile(client, draft, None)? {
        ReconcileOutcome::Matched(receipt) => return record_recovery(store, draft, receipt),
        ReconcileOutcome::UnmatchedNewReviews(new_ids) => {
            if !retry {
                bail!(
                    "New reviews exist, but none exactly match this attempt. Inspect GitHub; run recover --retry to acknowledge them if they are unrelated"
                );
            }
            let ids_display = new_ids
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let prompt = format!(
                "New review(s) [{ids_display}] exist on GitHub that do not match this attempt. Confirm on GitHub that this review was NOT submitted and those reviews are unrelated. Type yes to acknowledge them and enable retry: "
            );
            if confirm(&prompt)? {
                let archive = store.archive(draft)?;
                acknowledge_review_ids(draft, &new_ids);
                if let Some(attempt) = draft.attempt.take() {
                    draft.retry_history.push(attempt);
                }
                store.save(draft)?;
                println!(
                    "Acknowledged non-matching review(s) [{ids_display}] and enabled retry; no review sent. Previous state saved at {}. Run submit-comment, approve, or request-changes again when ready.",
                    archive.display()
                );
            } else {
                println!("Cancelled; uncertain attempt kept.");
            }
            return Ok(());
        }
        ReconcileOutcome::NoNewReviews => {}
    }
    if draft.attempt.is_none() {
        println!(
            "Retry is already enabled. Previous attempts will be checked again before submitting."
        );
        return Ok(());
    }
    if !retry {
        println!(
            "No matching review found. The attempt is still blocked; a delayed server response is possible. Check GitHub, then use recover --retry to explicitly enable another attempt."
        );
        return Ok(());
    }
    if confirm(
        "Confirm on GitHub that this review was NOT submitted. A delayed write could cause a duplicate. Type yes to enable a later retry: ",
    )? {
        let archive = store.archive(draft)?;
        if let Some(attempt) = draft.attempt.take() {
            draft.retry_history.push(attempt);
        }
        store.save(draft)?;
        println!(
            "Retry enabled; no review sent. Previous attempt saved at {}. Run submit-comment, approve, or request-changes again when ready.",
            archive.display()
        );
    } else {
        println!("Cancelled; uncertain attempt kept.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_compares_comment_multisets() {
        let payload = json!({
            "commit_id": "a".repeat(40),
            "comments": [
                {"path": "a.rs", "body": "one", "line": 3, "side": "RIGHT"},
                {"path": "a.rs", "body": "one", "line": 3, "side": "RIGHT"},
            ]
        });
        let comment = json!({
            "path": "a.rs", "body": "one", "side": "RIGHT",
            "original_commit_id": "a".repeat(40), "original_line": 3,
        });
        let other = json!({
            "path": "a.rs", "body": "two", "side": "RIGHT",
            "original_commit_id": "a".repeat(40), "original_line": 3,
        });
        assert!(comments_match(
            &[comment.clone(), comment.clone()],
            &payload
        ));
        assert!(!comments_match(&[comment, other], &payload));
    }
}
