//! Safe jj checkout guards (obstructions, ignore-rule changes) and local Git object reads.

use super::Client;
use super::parse::{validate_path, validate_sha};
use super::process::{jj_command, jj_workspace_command, run, run_allow_exit_1, text};
use crate::model::PullRequest;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

struct IgnoreCheck<'a> {
    work_tree: PathBuf,
    tracked: &'a HashMap<PathBuf, String>,
    target: &'a HashMap<PathBuf, String>,
    excludes_file: Option<PathBuf>,
}

impl Client {
    /// Snapshot current work, then edit a mutable PR head or create an empty
    /// child of an immutable head without overriding it. Creates no bookmarks.
    /// Returns the previous commit ID for recovery, including an empty commit
    /// that jj may hide when switching away. Never forces a conflicted checkout.
    /// Sparse workspaces, submodules, and non-UTF-8 paths are conservatively refused.
    /// The caller must serialize review operations; do not run other jj commands while switching.
    pub fn checkout_pr(&self, pr: &PullRequest) -> Result<String> {
        self.check_identity(pr)?;
        self.check_checkout_target(pr)?;
        ensure!(
            !self.commit_state("@")?.0,
            "Current jj @ has conflicts; resolve them before opening a PR"
        );
        let sparse = text(run(
            jj_command(&self.root).args(["sparse", "list"]),
            "inspect workspace sparsity",
        )?)?;
        ensure!(
            sparse.trim() == ".",
            "Opening a PR requires a full (non-sparse) jj working copy"
        );
        // A normal jj command snapshots edits and rejects stale workspaces. In particular,
        // do not use workspace update-stale, --ignore-working-copy, or --ignore-immutable.
        run(
            jj_workspace_command(&self.root).arg("status"),
            "snapshot current jj work (resolve conflicts, stale workspaces, or inaccessible files first)",
        )?;
        ensure!(
            !self.commit_state("@")?.0,
            "Current jj @ has conflicts; resolve them before opening a PR"
        );
        self.check_checkout_target(pr)?;
        let previous = self.checkout_commit()?;
        let result = (|| {
            ensure!(!self.commit_state("@")?.0, "Current jj @ has conflicts");
            let tracked = self.tree_entries(&previous)?;
            let target = self.tree_entries(&pr.head_sha)?;
            self.check_obstructions(&tracked, &target)?;
            self.check_ignore_changes(&previous, &pr.head_sha, &tracked, &target)?;
            let immutable = self.check_checkout_target(pr)?;
            let (action, operation) = if immutable {
                (
                    "new",
                    "create an empty child of the immutable PR head (stale workspaces are not overridden)",
                )
            } else {
                (
                    "edit",
                    "edit the exact PR head (immutable revisions and stale workspaces are not overridden)",
                )
            };
            run(
                jj_workspace_command(&self.root).args([action, &pr.head_sha]),
                operation,
            )?;
            self.ensure_checkout(pr)?;
            // Verify tracked files, but never put newly unignored local files into Git
            // objects, even if ignore rules or files changed concurrently with the guard.
            run(
                jj_workspace_command(&self.root).args([
                    "--config",
                    "snapshot.auto-track=\"none()\"",
                    "status",
                ]),
                "verify the checked-out working copy",
            )?;
            self.ensure_checkout(pr)?;
            Ok(previous.clone())
        })();
        result.with_context(|| {
            format!(
                "Previous work was snapshotted as {previous}. Return with: jj edit {previous} (or jj new {previous} if immutable); no rollback was attempted"
            )
        })
    }

    pub(super) fn commit_state(&self, revision: &str) -> Result<(bool, bool)> {
        let state = text(run(
            jj_command(&self.root).args([
                "log",
                "-r",
                revision,
                "--no-graph",
                "-T",
                "conflict ++ \"\\t\" ++ immutable",
            ]),
            "inspect the jj revision for conflicts and immutability",
        )?)?;
        match state.trim().split_once('\t') {
            Some((conflict @ ("true" | "false"), immutable @ ("true" | "false"))) => {
                Ok((conflict == "true", immutable == "true"))
            }
            _ => bail!("jj returned an unexpected revision state"),
        }
    }

    fn check_checkout_target(&self, pr: &PullRequest) -> Result<bool> {
        let (conflict, immutable) = self.commit_state(&pr.head_sha)?;
        ensure!(!conflict, "The PR head has jj conflicts; refusing checkout");
        Ok(immutable)
    }

    fn tree_entries(&self, sha: &str) -> Result<HashMap<PathBuf, String>> {
        validate_sha(sha)?;
        let bytes = run(
            self.git_command()
                .args(["ls-tree", "-r", "-z", "--full-tree", sha]),
            "inspect checkout paths",
        )?;
        let mut entries = HashMap::new();
        for entry in bytes.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
            let tab = entry
                .iter()
                .position(|b| *b == b'\t')
                .context("Invalid Git tree entry")?;
            let kind = std::str::from_utf8(&entry[..tab])?;
            ensure!(
                !kind.starts_with("160000 "),
                "Submodule checkouts are not supported; refusing to change this workspace"
            );
            let path =
                std::str::from_utf8(&entry[tab + 1..]).context("Checkout paths must be UTF-8")?;
            validate_path(path)?;
            ensure!(
                !path
                    .split('/')
                    .any(|part| part.eq_ignore_ascii_case(".git")
                        || part.eq_ignore_ascii_case(".jj")),
                "PR tree contains a reserved repository path"
            );
            entries.insert(PathBuf::from(path), kind.to_owned());
        }
        Ok(entries)
    }

    fn check_obstructions(
        &self,
        tracked: &HashMap<PathBuf, String>,
        target: &HashMap<PathBuf, String>,
    ) -> Result<()> {
        for path in target.keys() {
            let mut relative = PathBuf::new();
            let parts: Vec<_> = path.components().collect();
            for (index, part) in parts.iter().enumerate() {
                relative.push(part);
                let full = self.root.join(&relative);
                let metadata = match fs::symlink_metadata(&full) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                    Err(error) => return Err(error).context("Cannot inspect a checkout path"),
                };
                if metadata.is_dir() {
                    if index + 1 == parts.len() {
                        check_tracked_directory(&self.root, &relative, tracked)?;
                    }
                } else {
                    ensure!(
                        tracked.contains_key(&relative),
                        "Untracked or ignored file obstructs PR checkout: {}",
                        relative.display()
                    );
                    // jj removes a tracked file/symlink before replacing it with a directory.
                    break;
                }
            }
        }
        Ok(())
    }

    fn check_ignore_changes(
        &self,
        previous: &str,
        target_sha: &str,
        tracked: &HashMap<PathBuf, String>,
        target: &HashMap<PathBuf, String>,
    ) -> Result<()> {
        let temporary = tempfile::Builder::new()
            .prefix("zed-pr-review-ignore-")
            .tempdir_in(&self.git_dir)?;
        let work_tree = temporary.path().join("worktree");
        fs::create_dir(&work_tree)?;
        // Git resolves a relative core.excludesFile from the work tree. Preserve that
        // meaning while checking another directory; info/exclude still uses our Git dir.
        let excludes_file = match run_allow_exit_1(
            self.git_command()
                .args(["config", "--null", "--path", "--get", "core.excludesFile"]),
            "read Git's global ignore configuration",
        )? {
            Some(stdout) => {
                let value = text(stdout)?;
                let path = PathBuf::from(
                    value
                        .strip_suffix('\0')
                        .context("Invalid Git ignore configuration")?,
                );
                Some(if path.is_absolute() {
                    path
                } else {
                    self.root.join(path)
                })
            }
            None => None,
        };
        let check = IgnoreCheck {
            work_tree,
            tracked,
            target,
            excludes_file,
        };
        self.check_external_ignores(&check)?;
        for (path, kind) in check.target {
            if path.file_name().is_none_or(|name| name != ".gitignore") {
                continue;
            }
            let path_text = path.to_str().context("Ignore paths must be UTF-8")?;
            ensure!(
                kind.starts_with("100644 blob ") || kind.starts_with("100755 blob "),
                "Non-regular target .gitignore files are not supported for safe checkout"
            );
            let destination = check.work_tree.join(path);
            fs::create_dir_all(destination.parent().unwrap())?;
            fs::write(destination, self.blob(target_sha, path_text)?)?;
        }
        // The backing Git index need not describe jj @ (especially when non-colocated).
        // Populate only a private index from the already-snapshotted commit. No -u, no
        // working-copy reads, and no private file contents are added to the object store.
        let index = temporary.path().join("index");
        run(
            self.ignore_command(&self.root, &check)
                .env("GIT_INDEX_FILE", &index)
                .args(["read-tree", previous]),
            "prepare a private index for checking ignored paths",
        )?;
        let ignored = run(
            self.ignore_command(&self.root, &check)
                .env("GIT_INDEX_FILE", &index)
                .args([
                    "ls-files",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "--directory",
                    "-z",
                    "--",
                    ".",
                    ":(exclude).jj",
                    ":(exclude).git",
                ]),
            "list previously ignored local paths",
        )?;
        let paths = ignored
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| {
                let path = std::str::from_utf8(path)
                    .context("Ignored paths must be UTF-8 for safe checkout")?
                    .trim_end_matches('/');
                validate_path(path)?;
                Ok(PathBuf::from(path))
            })
            .collect::<Result<Vec<_>>>()?;
        self.check_ignored_paths(&check, paths)
    }

    fn check_external_ignores(&self, check: &IgnoreCheck<'_>) -> Result<()> {
        let info = text(run(
            self.git_command()
                .args(["rev-parse", "--git-path", "info/exclude"]),
            "locate repository ignore rules",
        )?)?;
        let mut paths = vec![self.root.join(info.trim_end_matches(['\r', '\n']))];
        let global = check.excludes_file.clone().or_else(|| {
            std::env::var_os("XDG_CONFIG_HOME")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
                })
                .map(|config| config.join("git/ignore"))
        });
        paths.extend(global);
        for path in paths {
            let resolved = match path.canonicalize() {
                Ok(path) => path,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error).context("Cannot resolve an external ignore file"),
            };
            if let Ok(relative) = resolved.strip_prefix(&self.root)
                && let Some(before) = check.tracked.get(relative)
            {
                // Global/info excludes can point back into this checkout. Do not
                // assume their current contents survive if the PR changes them.
                ensure!(
                    check.target.get(relative) == Some(before),
                    "A repository/global ignore file changes at the PR head; refusing checkout: {}",
                    relative.display()
                );
            }
        }
        Ok(())
    }

    fn ignore_command(&self, work_tree: &Path, check: &IgnoreCheck<'_>) -> Command {
        let mut command = self.git_command();
        command
            .current_dir(work_tree)
            .arg("--work-tree")
            .arg(work_tree)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.sparseCheckout=false",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "submodule.recurse=false",
            ]);
        if let Some(path) = &check.excludes_file {
            let mut setting = std::ffi::OsString::from("core.excludesFile=");
            setting.push(path);
            command.arg("-c").arg(setting);
        }
        command
    }

    fn ignored_paths(
        &self,
        work_tree: &Path,
        check: &IgnoreCheck<'_>,
        paths: &[String],
    ) -> Result<HashSet<String>> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        // A file avoids pipe deadlocks when both the input and Git's output exceed
        // the pipe buffer. NUL delimiters preserve spaces and newlines in filenames.
        let mut input = tempfile::tempfile_in(&self.git_dir)?;
        for path in paths {
            input.write_all(path.as_bytes())?;
            input.write_all(b"\0")?;
        }
        input.rewind()?;
        let output = self
            .ignore_command(work_tree, check)
            .args(["check-ignore", "--no-index", "-z", "--stdin"])
            .stdin(input)
            .output()
            .context("Cannot check local ignore rules")?;
        ensure!(
            matches!(output.status.code(), Some(0 | 1)),
            "Cannot check local ignore rules safely"
        );
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| {
                Ok(std::str::from_utf8(path)
                    .context("Git returned a non-UTF-8 ignored path")?
                    .to_owned())
            })
            .collect()
    }

    fn check_ignored_paths(
        &self,
        check: &IgnoreCheck<'_>,
        mut pending: Vec<PathBuf>,
    ) -> Result<()> {
        let mut checked_ancestors = HashSet::new();
        while !pending.is_empty() {
            let mut candidates = Vec::new();
            for path in pending {
                if check.tracked.contains_key(&path) {
                    continue;
                }
                // Untracked .gitignore files survive the switch. Copy each once, before
                // querying the batch, including review state's retained '*' rule.
                for ancestor in path.ancestors().skip(1) {
                    if !checked_ancestors.insert(ancestor.to_path_buf()) {
                        continue;
                    }
                    let ignore = ancestor.join(".gitignore");
                    if check.tracked.contains_key(&ignore) || check.target.contains_key(&ignore) {
                        continue;
                    }
                    match fs::symlink_metadata(self.root.join(&ignore)) {
                        Ok(metadata) if metadata.is_file() => {
                            let destination = check.work_tree.join(&ignore);
                            fs::create_dir_all(destination.parent().unwrap())?;
                            fs::write(destination, fs::read(self.root.join(ignore))?)?;
                        }
                        Ok(metadata) if metadata.is_symlink() => {} // Git does not follow these.
                        Ok(_) => bail!(
                            "Non-regular local .gitignore files are not supported for safe checkout"
                        ),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(error).context("Cannot inspect a retained ignore file");
                        }
                    }
                }
                let metadata = fs::symlink_metadata(self.root.join(&path))
                    .context("An ignored local path changed while checking checkout safety")?;
                let path_text = path
                    .to_str()
                    .context("Ignored paths must be UTF-8 for safe checkout")?;
                validate_path(path_text)?;
                let query = if metadata.is_dir() {
                    format!("{path_text}/")
                } else {
                    path_text.to_owned()
                };
                candidates.push((path, query, metadata.is_dir()));
            }
            let queries: Vec<_> = candidates
                .iter()
                .map(|(_, query, _)| query.clone())
                .collect();
            let ignored = self.ignored_paths(&check.work_tree, check, &queries)?;
            pending = Vec::new();
            let mut exposed = Vec::new();
            for (path, query, directory) in candidates {
                if ignored.contains(&query) {
                    continue;
                }
                if directory {
                    // Descend only when the target does not ignore the entire directory.
                    // Process all siblings together rather than spawning Git per path.
                    for entry in fs::read_dir(self.root.join(&path))? {
                        pending.push(path.join(entry?.file_name()));
                    }
                } else {
                    exposed.push(query);
                }
            }
            let previously_ignored = self.ignored_paths(&self.root, check, &exposed)?;
            for path in exposed {
                ensure!(
                    !previously_ignored.contains(&path),
                    "Local path would no longer be ignored at the PR head: {}; keep it ignored or move it outside the workspace before opening the PR",
                    path
                );
            }
        }
        Ok(())
    }

    /// Read raw blob bytes. cat-file does not apply textconv or working-tree filters.
    pub fn blob(&self, sha: &str, path: &str) -> Result<Vec<u8>> {
        validate_sha(sha)?;
        validate_path(path)?;
        run(
            self.git_command()
                .args(["cat-file", "blob", &format!("{sha}:{path}")]),
            "read local Git blob (objects must already be present; fetch explicitly if needed)",
        )
    }

    pub fn merge_base(&self, pr: &PullRequest) -> Result<String> {
        self.check_identity(pr)?;
        for (label, sha) in [("base", &pr.base_sha), ("head", &pr.head_sha)] {
            let kind = run(self.git_command().args(["cat-file", "-t", sha]), "inspect local Git commit")
                .with_context(|| format!("Pinned PR {label} commit {sha} is unavailable locally; fetch the corresponding branch explicitly with jj git fetch, then retry. No fetch was attempted"))?;
            ensure!(
                text(kind)?.trim() == "commit",
                "Pinned PR {label} SHA is not a commit"
            );
        }
        let output = text(run(
            self.git_command()
                .args(["merge-base", "--all", &pr.head_sha, &pr.base_sha]),
            "find a local merge base (fetch missing history explicitly with jj git fetch, then retry)",
        )?)?;
        let bases: Vec<_> = output.lines().collect();
        ensure!(
            bases.len() == 1,
            "Expected one merge base for the pinned PR commits; found {}",
            bases.len()
        );
        validate_sha(bases[0])?;
        Ok(bases[0].to_ascii_lowercase())
    }
}

fn check_tracked_directory(
    root: &Path,
    relative: &Path,
    tracked: &HashMap<PathBuf, String>,
) -> Result<()> {
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            check_tracked_directory(root, &path, tracked)?;
        } else {
            ensure!(
                tracked.contains_key(&path),
                "Untracked or ignored file obstructs PR checkout: {}",
                path.display()
            );
        }
    }
    Ok(())
}
