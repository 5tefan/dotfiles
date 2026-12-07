mod state_dir;

pub use state_dir::{check_incoming_head, default_directory, prepare_directory, private_directory};

use crate::model::{Comment, PullRequest};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use state_dir::regular_file_or_missing;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Attempt {
    pub payload: Value,
    pub previous_review_ids: Vec<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Receipt {
    pub id: u64,
    pub url: String,
    pub state: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Draft {
    pub version: u32,
    pub pr: PullRequest,
    pub comments: Vec<Comment>,
    pub attempt: Option<Attempt>,
    #[serde(default)]
    pub retry_history: Vec<Attempt>,
    pub submitted: Option<Receipt>,
}

impl Draft {
    pub fn new(pr: PullRequest) -> Self {
        Self {
            version: 1,
            pr,
            comments: vec![],
            attempt: None,
            retry_history: vec![],
            submitted: None,
        }
    }

    pub fn editable(&self) -> Result<()> {
        ensure!(
            self.attempt.is_none(),
            "A submission may already have reached GitHub. Run recover before editing, discarding, or submitting again"
        );
        Ok(())
    }

    /// Pending comments that have not yet been submitted.
    /// Legacy drafts saved before clearing on submit may still carry old comments alongside a receipt.
    pub fn pending_comments(&self) -> &[Comment] {
        if self.submitted.is_some() {
            &[]
        } else {
            &self.comments
        }
    }

    /// Return the submitted receipt only when it belongs to `pr`'s current revision.
    pub fn submitted_for(&self, pr: &PullRequest) -> Option<&Receipt> {
        if self.pr.same_revision(pr) {
            self.submitted.as_ref()
        } else {
            None
        }
    }

    /// Prepare this draft in memory for a new review round on `pr`.
    /// Rolling over a previously submitted draft does not write to disk until the caller saves.
    pub fn prepare_for_review(&mut self, pr: &PullRequest) -> Result<()> {
        self.editable()?;
        if self.submitted.is_some() {
            *self = Draft::new(pr.clone());
            return Ok(());
        }
        if !self.pr.same_revision(pr) {
            if self.comments.is_empty() && self.retry_history.is_empty() {
                *self = Draft::new(pr.clone());
                return Ok(());
            }
            self.check_revision(pr)?;
        }
        Ok(())
    }

    /// Record an in-flight submission attempt on disk before posting to GitHub.
    pub fn begin_attempt(&mut self, store: &Store, attempt: Attempt) -> Result<()> {
        self.editable()?;
        ensure!(
            self.submitted.is_none(),
            "Review was already submitted; prepare a new round before submitting again"
        );
        self.attempt = Some(attempt);
        store.save(self)
    }

    /// Archive the current draft, record any acknowledged unrelated review IDs on tracked
    /// attempts, move any in-flight attempt into `retry_history`, and save the draft so
    /// another submission can be attempted.
    pub fn enable_retry(
        &mut self,
        store: &Store,
        acknowledged_review_ids: &[u64],
    ) -> Result<PathBuf> {
        ensure!(
            self.submitted.is_none(),
            "Review was already submitted; cannot enable retry"
        );
        let archive = store.archive(self)?;
        for attempt in self.retry_history.iter_mut().chain(self.attempt.iter_mut()) {
            for &id in acknowledged_review_ids {
                if !attempt.previous_review_ids.contains(&id) {
                    attempt.previous_review_ids.push(id);
                }
            }
        }
        if let Some(attempt) = self.attempt.take() {
            self.retry_history.push(attempt);
        }
        store.save(self)?;
        Ok(archive)
    }

    /// Update the body (and optionally set the `agent` flag) of a pending comment by
    /// zero-based index and persist the draft.
    pub fn edit_comment(
        &mut self,
        store: &Store,
        index: usize,
        body: String,
        mark_agent: bool,
    ) -> Result<()> {
        self.editable()?;
        ensure!(
            self.submitted.is_none(),
            "No pending comments; the previous review was already submitted"
        );
        let len = self.comments.len();
        let comment = self
            .comments
            .get_mut(index)
            .with_context(|| format!("Comment index {} is out of range (1..={len})", index + 1))?;
        comment.body = body;
        comment.agent |= mark_agent;
        store.save(self)
    }

    /// Remove a pending comment by zero-based index and persist the draft.
    pub fn remove_comment(&mut self, store: &Store, index: usize) -> Result<Comment> {
        self.editable()?;
        ensure!(
            self.submitted.is_none(),
            "No pending comments; the previous review was already submitted"
        );
        ensure!(
            index < self.comments.len(),
            "Comment index {} is out of range (1..={})",
            index + 1,
            self.comments.len()
        );
        let removed = self.comments.remove(index);
        store.save(self)?;
        Ok(removed)
    }

    /// Record a verified GitHub receipt, archiving any submitted inline comments and clearing
    /// pending state so follow-up review rounds start clean.
    pub fn record_submitted(&mut self, store: &Store, receipt: Receipt) -> Result<()> {
        self.submitted = Some(receipt);
        self.attempt = None;
        if !self.comments.is_empty() {
            let _ = store.archive(self);
        }
        self.comments.clear();
        self.retry_history.clear();
        store.save(self)
    }

    pub fn check_revision(&self, pr: &PullRequest) -> Result<()> {
        ensure!(
            self.pr.same_revision(pr),
            "The PR head, base, or identity has changed. Existing comments were kept. Inspect them with list, then abandon the draft (ctrl-shift-x -> 1) or run discard to review the new revision"
        );
        Ok(())
    }
}

pub struct Store {
    pub directory: PathBuf,
    // Keep the file open for the entire operation, including terminal/editor input.
    // OS locks are released even when Ctrl-C or a crash skips Rust destructors.
    _lock: File,
}

impl Store {
    pub fn open(base: &Path, pr: &PullRequest) -> Result<Self> {
        private_directory(base)?;
        Self::at(&base.join(draft_key(pr)))
    }

    pub fn at(directory: &Path) -> Result<Self> {
        private_directory(directory)?;
        let directory = directory.canonicalize()?;
        let lock = open_lock(&directory)?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    /// Open an existing draft directory (e.g. from `--draft-dir`) without creating
    /// directories or changing permissions. Verifies that `directory` is an existing
    /// non-symlink directory containing a regular (non-symlink) `draft.json` before
    /// opening `lock`.
    pub fn open_existing(directory: &Path) -> Result<Self> {
        let dir_meta = fs::symlink_metadata(directory)
            .with_context(|| format!("Draft directory does not exist: {}", directory.display()))?;
        ensure!(
            dir_meta.is_dir() && !dir_meta.file_type().is_symlink(),
            "Draft directory must be an existing non-symlink directory: {}",
            directory.display()
        );
        let draft_path = directory.join("draft.json");
        let draft_meta = fs::symlink_metadata(&draft_path).with_context(|| {
            format!(
                "Draft directory {} does not contain draft.json",
                directory.display()
            )
        })?;
        ensure!(
            draft_meta.is_file(),
            "State file must be a regular file, not a symlink: {}",
            draft_path.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                draft_meta.nlink() == 1,
                "State file must not have hard links: {}",
                draft_path.display()
            );
        }
        let directory = directory.canonicalize()?;
        let lock = open_lock(&directory)?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    pub fn load(&self) -> Result<Option<Draft>> {
        load_draft_readonly(&self.directory)
    }

    pub fn save(&self, draft: &Draft) -> Result<()> {
        self.write_json("draft.json", draft)
    }

    pub fn write_json(&self, name: &str, value: &impl Serialize) -> Result<()> {
        ensure!(
            !name.is_empty()
                && !name.contains('/')
                && !name.contains('\\')
                && name != "."
                && name != "..",
            "Invalid state filename"
        );
        ensure!(
            name != "lock" && name != ".gitignore",
            "Reserved state filename"
        );
        regular_file_or_missing(&self.directory.join(name))?;
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer_pretty(&mut file, value)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(self.directory.join(name))
            .map_err(|error| error.error)?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        regular_file_or_missing(&self.directory.join("draft.json"))?;
        match fs::remove_file(self.directory.join("draft.json")) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("Cannot clear archived draft"),
        }
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    pub fn archive(&self, draft: &Draft) -> Result<PathBuf> {
        let mut file = tempfile::Builder::new()
            .prefix("archive-")
            .suffix(".json")
            .tempfile_in(&self.directory)?;
        serde_json::to_writer_pretty(&mut file, draft)?;
        file.as_file().sync_all()?;
        let (_, path) = file.keep()?;
        Ok(path)
    }
}

fn open_lock(directory: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock_path = directory.join("lock");
    regular_file_or_missing(&lock_path)?;
    let lock = options.open(lock_path)?;
    lock.try_lock().map_err(|error| {
        anyhow::anyhow!(
            "Another review command is using {}: {error}",
            directory.display()
        )
    })?;
    Ok(lock)
}

/// Read `draft.json` from `directory` without acquiring a lock or creating files.
/// Returns `Ok(None)` when `draft.json` does not exist, and errors on symlinks,
/// corrupt JSON, or unsupported draft versions.
pub fn load_draft_readonly(directory: &Path) -> Result<Option<Draft>> {
    let path = directory.join("draft.json");
    regular_file_or_missing(&path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Cannot read draft"),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).context("Cannot read draft")?;
    let draft: Draft = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "Invalid draft at {}; no data was overwritten",
            path.display()
        )
    })?;
    ensure!(
        draft.version == 1,
        "Unsupported draft version {}",
        draft.version
    );
    Ok(Some(draft))
}

pub fn draft_key(pr: &PullRequest) -> String {
    let identity = format!(
        "{}\n{}\n{}\n{}",
        pr.host.to_ascii_lowercase(),
        pr.repo.to_ascii_lowercase(),
        pr.number,
        pr.reviewer.to_ascii_lowercase()
    );
    format!("{:x}", Sha256::digest(identity))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr() -> PullRequest {
        PullRequest {
            host: "github.com".into(),
            repo: "a/b".into(),
            number: 42,
            url: "https://github.com/a/b/pull/42".into(),
            title: "Review".into(),
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            head_repo: "a/b".into(),
            head_ref: "topic".into(),
            author: "author".into(),
            reviewer: "reviewer".into(),
        }
    }

    fn comment(body: &str) -> Comment {
        Comment {
            path: "src/lib.rs".into(),
            start_line: 10,
            line: 10,
            column: 1,
            selected_text: "let x = 1;".into(),
            body: body.into(),
            agent: false,
        }
    }

    #[test]
    fn locks_release_and_atomic_writes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), &pr()).unwrap();
        assert!(Store::open(dir.path(), &pr()).is_err());
        assert!(store.load().unwrap().is_none());
        let draft = Draft::new(pr());
        store.save(&draft).unwrap();
        assert!(store.load().unwrap().unwrap().pr.same_revision(&pr()));
        store.save(&draft).unwrap();
        drop(store);
        assert!(Store::open(dir.path(), &pr()).is_ok());
    }

    #[test]
    fn drafts_are_separate_by_repository_pr_and_account() {
        let dir = tempfile::tempdir().unwrap();
        let first = Store::open(dir.path(), &pr()).unwrap();
        for field in ["repo", "reviewer", "number", "host"] {
            let mut other = pr();
            match field {
                "repo" => other.repo = "other/repo".into(),
                "reviewer" => other.reviewer = "other".into(),
                "host" => other.host = "github.example.com".into(),
                _ => other.number += 1,
            }
            assert_ne!(
                first.directory,
                Store::open(dir.path(), &other).unwrap().directory
            );
        }
    }

    #[test]
    fn unsafe_state_cannot_be_edited() {
        let mut draft = Draft::new(pr());
        let mut updated = pr();
        updated.base_sha = "c".repeat(40);
        assert!(draft.check_revision(&updated).is_err());
        draft.attempt = Some(Attempt {
            payload: Value::Null,
            previous_review_ids: vec![],
        });
        assert!(draft.editable().is_err());
        assert!(draft.prepare_for_review(&pr()).is_err());
        draft.attempt = None;
        draft.submitted = Some(Receipt {
            id: 1,
            url: String::new(),
            state: "APPROVED".into(),
        });
        assert!(draft.editable().is_ok());
        assert!(draft.submitted_for(&pr()).is_some());
        assert!(draft.submitted_for(&updated).is_none());
        assert!(draft.pending_comments().is_empty());
        draft.prepare_for_review(&updated).unwrap();
        assert!(draft.submitted.is_none());
        assert!(draft.pr.same_revision(&updated));
    }

    #[test]
    fn state_transition_helpers_enforce_invariants_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), &pr()).unwrap();
        let mut draft = Draft::new(pr());
        draft.comments.push(comment("first"));
        draft.comments.push(comment("second"));
        store.save(&draft).unwrap();

        draft
            .edit_comment(&store, 0, "updated".into(), true)
            .unwrap();
        assert_eq!(draft.comments[0].body, "updated");
        assert!(draft.comments[0].agent);
        assert!(draft.edit_comment(&store, 5, "oob".into(), false).is_err());

        let removed = draft.remove_comment(&store, 1).unwrap();
        assert_eq!(removed.body, "second");
        assert_eq!(draft.comments.len(), 1);
        assert!(draft.remove_comment(&store, 5).is_err());

        draft
            .begin_attempt(
                &store,
                Attempt {
                    payload: serde_json::json!({"event": "COMMENT"}),
                    previous_review_ids: vec![10],
                },
            )
            .unwrap();
        assert!(draft.attempt.is_some());
        assert!(
            draft
                .edit_comment(&store, 0, "blocked".into(), false)
                .is_err()
        );
        assert!(draft.remove_comment(&store, 0).is_err());
        assert!(
            draft
                .begin_attempt(
                    &store,
                    Attempt {
                        payload: Value::Null,
                        previous_review_ids: vec![],
                    }
                )
                .is_err()
        );

        let archive = draft.enable_retry(&store, &[10, 20]).unwrap();
        assert!(archive.exists());
        assert!(draft.attempt.is_none());
        assert_eq!(draft.retry_history.len(), 1);
        assert_eq!(draft.retry_history[0].previous_review_ids, vec![10, 20]);

        let reloaded = store.load().unwrap().unwrap();
        assert_eq!(reloaded.comments.len(), 1);
        assert_eq!(reloaded.comments[0].body, "updated");
        assert_eq!(reloaded.retry_history.len(), 1);
    }

    #[test]
    fn corrupt_or_future_drafts_are_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), &pr()).unwrap();
        fs::write(store.directory.join("draft.json"), "bad JSON").unwrap();
        assert!(store.load().is_err());
        assert!(load_draft_readonly(&store.directory).is_err());
        let mut draft = Draft::new(pr());
        draft.version = 99;
        store.save(&draft).unwrap();
        assert!(store.load().is_err());
        assert!(load_draft_readonly(&store.directory).is_err());
    }

    #[test]
    fn open_existing_and_load_draft_readonly_enforce_safety() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        assert!(Store::open_existing(&missing).is_err());
        assert!(
            !missing.exists(),
            "open_existing must not create directories"
        );
        assert!(load_draft_readonly(&missing).unwrap().is_none());

        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert!(Store::open_existing(&empty).is_err());
        assert!(
            !empty.join("lock").exists(),
            "open_existing must not create lock without draft.json"
        );

        let store = Store::open(dir.path(), &pr()).unwrap();
        store.save(&Draft::new(pr())).unwrap();
        let draft_dir = store.directory.clone();
        drop(store);

        let loaded = load_draft_readonly(&draft_dir).unwrap().unwrap();
        assert!(loaded.pr.same_revision(&pr()));

        let reopened = Store::open_existing(&draft_dir).unwrap();
        assert!(reopened.load().unwrap().is_some());
        drop(reopened);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_dir = dir.path().join("link-dir");
            symlink(&draft_dir, &link_dir).unwrap();
            assert!(Store::open_existing(&link_dir).is_err());
        }
    }
}
