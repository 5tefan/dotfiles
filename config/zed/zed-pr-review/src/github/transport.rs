//! Explicit, hardened PR Git transport, prefetch cache, and source-branch tracking.

use super::Client;
use super::parse::{source_url_matches, validate_bookmark, validate_repo, validate_sha};
use super::process::{
    jj_command, run, run_allow_exit_1, run_with_input, successful_output, text, transport_token,
};
use crate::model::PullRequest;
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::process::Command;

#[derive(Debug, PartialEq, Eq)]
struct SourceRemote {
    name: String,
    url: String,
}

#[derive(Debug)]
struct SourceBookmark {
    remote: String,
    target: Option<String>,
    tracked: bool,
}

impl Client {
    /// Fetch pinned history without invoking jj, importing refs, taking a workspace/draft
    /// lock, or changing files. The caller supplies the base branch from its live PR read.
    /// These refs are outside jj's import namespaces and, like foreground transport refs,
    /// intentionally remain reachable after use; no automatic eviction is performed.
    pub fn prefetch_pr(&self, pr: &PullRequest, base_ref: &str) -> Result<()> {
        self.check_identity(pr)?;
        validate_bookmark(base_ref)?;
        let source = self.source_remote(pr)?;
        let namespace = self.prefetch_namespace(pr, base_ref, source.as_ref())?;
        if self
            .prefetched_base(pr, base_ref, &namespace, source.is_some())?
            .is_some()
        {
            return Ok(());
        }
        // A cache miss can leave old refs, including a partial fork fetch. Never let
        // fetch dereference one of those names into a user branch (even if dangling).
        for suffix in ["head", "base", "source"] {
            let symbolic = self
                .git_command()
                .args(["symbolic-ref", "--quiet", &format!("{namespace}/{suffix}")])
                .output()?;
            ensure!(
                symbolic.status.code() == Some(1),
                "Cannot prefetch over a symbolic or unreadable cache ref"
            );
        }
        let url = format!("https://{}/{}.git", self.host, self.repo);
        self.check_transport_url(&self.repo, &url)?;
        if let Some(source) = &source {
            self.check_transport_url(&pr.head_repo, &source.url)?;
        }
        let shallow = text(run(
            self.git_command()
                .args(["rev-parse", "--is-shallow-repository"]),
            "inspect repository history depth",
        )?)?;
        let mut fetch = self.pr_fetch_command_for(&self.repo);
        if shallow.trim() == "true" {
            fetch.arg("--unshallow");
        }
        fetch.args([
            "--",
            &url,
            &format!("refs/pull/{}/head:{namespace}/head", pr.number),
            &format!("refs/heads/{base_ref}:{namespace}/base"),
        ]);
        let same_repo = pr.head_repo.eq_ignore_ascii_case(&self.repo);
        if source.is_some() && same_repo {
            fetch.arg(format!("refs/heads/{}:{namespace}/source", pr.head_ref));
        }
        run(
            &mut fetch,
            "prefetch the pinned PR and base history (check gh authentication)",
        )?;
        if let Some(source) = source.as_ref().filter(|_| !same_repo) {
            run(
                self.pr_fetch_command_for(&pr.head_repo).args([
                    "--",
                    &source.url,
                    &format!("refs/heads/{}:{namespace}/source", pr.head_ref),
                ]),
                "prefetch only the PR source branch",
            )?;
        }
        ensure!(
            self.prefetched_base(pr, base_ref, &namespace, source.is_some())?
                .is_some(),
            "Prefetched head/source does not match the pinned PR, or base does not contain the pinned commit; resolve the PR again"
        );
        self.merge_base(pr)?;
        ensure!(
            self.source_remote(pr)? == source,
            "PR source remote changed during prefetch; retry"
        );
        Ok(())
    }

    fn prefetch_namespace(
        &self,
        pr: &PullRequest,
        base_ref: &str,
        source: Option<&SourceRemote>,
    ) -> Result<String> {
        // Length-delimited JSON avoids ambiguous concatenation. Cosmetic PR fields and
        // the reviewer do not affect transport; source configuration affects tracking.
        let key = serde_json::to_vec(&(
            1,
            self.host.to_ascii_lowercase(),
            self.repo.to_ascii_lowercase(),
            pr.number,
            pr.head_sha.to_ascii_lowercase(),
            pr.base_sha.to_ascii_lowercase(),
            pr.head_repo.to_ascii_lowercase(),
            &pr.head_ref,
            base_ref,
            source.map(|source| (&source.name, &source.url)),
        ))?;
        Ok(format!(
            "refs/zed-pr-review-prefetch/{:x}",
            Sha256::digest(key)
        ))
    }

    fn prefetched_base(
        &self,
        pr: &PullRequest,
        base_ref: &str,
        namespace: &str,
        has_source: bool,
    ) -> Result<Option<String>> {
        // Inspect only this key, in one Git process, rather than enumerating and probing
        // each retained PR. Missing, symbolic, non-commit, or stale entries are misses.
        let listing = text(run(
            self.git_command().args([
                "for-each-ref",
                "--format=%(refname)%09%(objectname)%09%(objecttype)%09%(symref)",
                &format!("{namespace}/"),
            ]),
            "inspect prefetched PR refs",
        )?)?;
        let mut refs = BTreeMap::new();
        for line in listing.lines() {
            let fields: Vec<_> = line.split('\t').collect();
            ensure!(fields.len() == 4, "Unexpected prefetched Git ref state");
            if fields[2] == "commit" && fields[3].is_empty() {
                validate_sha(fields[1])?;
                refs.insert(fields[0], fields[1]);
            }
        }
        for suffix in if has_source {
            &["head", "source"][..]
        } else {
            &["head"][..]
        } {
            if !refs
                .get(format!("{namespace}/{suffix}").as_str())
                .is_some_and(|sha| sha.eq_ignore_ascii_case(&pr.head_sha))
            {
                return Ok(None);
            }
        }
        let Some(base) = refs.get(format!("{namespace}/base").as_str()) else {
            return Ok(None);
        };
        if self.check_base_history(pr, base_ref, base).is_err() {
            return Ok(None);
        }
        Ok(Some((*base).to_owned()))
    }

    fn publish_prefetched_refs(&self, refs: &[(String, String)]) -> Result<()> {
        // Create all refs atomically, without dereferencing or overwriting any existing
        // name. Publish verified object IDs, not cache ref names that could change.
        let input: String = refs
            .iter()
            .map(|(reference, sha)| format!("create {reference} {sha}\n"))
            .collect();
        run_with_input(
            self.git_command().args([
                "-c",
                "core.hooksPath=/dev/null",
                "update-ref",
                "--no-deref",
                "--stdin",
            ]),
            input.as_bytes(),
            "publish prefetched PR refs locally",
        )?;
        Ok(())
    }

    /// Fetch the pinned PR/base into private refs, including forks without a source remote.
    /// If exactly one configured remote identifies the source repository, also fetch only
    /// its source branch, verify the pinned head, and track it. Refuse ambiguous remotes,
    /// conflicting local bookmarks, and pending Git ref changes.
    ///
    /// Use hardened HTTPS fetch/import rather than `jj git fetch`: configured transports,
    /// refspecs, URL rewrites, and automatic tracking must not widen this operation.
    /// No snapshot or working-copy update occurs here. Serialize this with other repository
    /// operations. The caller must prepare storage against `pr.head_sha` before checkout.
    pub fn fetch_pr(&self, pr: &PullRequest) -> Result<()> {
        self.check_identity(pr)?;
        let base_ref = self.pinned_base_ref(pr)?;
        let before = self.checkout_commit()?;
        let source = self.source_remote(pr)?;
        self.check_import_refs(&[])?;
        let cache_namespace = self.prefetch_namespace(pr, &base_ref, source.as_ref())?;
        let cached_base =
            self.prefetched_base(pr, &base_ref, &cache_namespace, source.is_some())?;
        let url = format!("https://{}/{}.git", self.host, self.repo);
        self.check_transport_url(&self.repo, &url)?;
        let token = transport_token(&self.git_dir)?;
        let namespace = token
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .context("Invalid transport token")?;
        let head_ref = format!("refs/heads/zed-pr-review/{namespace}/head");
        let fetched_base = format!("refs/heads/zed-pr-review/{namespace}/base");

        let existing = run(
            self.git_command().args([
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/heads/zed-pr-review/{namespace}"),
            ]),
            "verify that the PR fetch namespace is unused",
        )?;
        ensure!(
            existing.is_empty(),
            "PR fetch namespace already exists; no refs were overwritten, retry"
        );
        if let Some(actual_base) = &cached_base {
            let mut refs = vec![
                (head_ref.clone(), pr.head_sha.clone()),
                (fetched_base.clone(), actual_base.clone()),
            ];
            if let Some(source) = &source {
                self.check_transport_url(&pr.head_repo, &source.url)?;
                refs.push((
                    format!("refs/heads/zed-pr-review/{namespace}/source"),
                    pr.head_sha.clone(),
                ));
            }
            self.publish_prefetched_refs(&refs)?;
        } else {
            let shallow = text(run(
                self.git_command()
                    .args(["rev-parse", "--is-shallow-repository"]),
                "inspect repository history depth",
            )?)?;
            let mut fetch = self.pr_fetch_command_for(&self.repo);
            if shallow.trim() == "true" {
                fetch.arg("--unshallow");
            }
            fetch.args([
                "--",
                &url,
                &format!("refs/pull/{}/head:{head_ref}", pr.number),
                &format!("refs/heads/{base_ref}:{fetched_base}"),
            ]);
            run(
                &mut fetch,
                "fetch the pinned PR and base history (check gh authentication)",
            )?;
        }
        let actual_head = self
            .git_ref_target(&head_ref)?
            .context("Fetched PR head ref is missing")?;
        ensure!(
            actual_head.eq_ignore_ascii_case(&pr.head_sha),
            "PR #{} head moved during fetch: expected {}, fetched {}. Resolve the PR again before opening it",
            pr.number,
            pr.head_sha,
            actual_head
        );
        let actual_base = self
            .git_ref_target(&fetched_base)?
            .context("Fetched PR base ref is missing")?;
        self.check_base_history(pr, &base_ref, &actual_base)?;
        let mut imported_refs = vec![
            (head_ref.clone(), pr.head_sha.clone()),
            (fetched_base.clone(), actual_base),
        ];
        if let Some(source) = &source {
            let source_ref = format!("refs/heads/zed-pr-review/{namespace}/source");
            if cached_base.is_none() {
                self.check_transport_url(&pr.head_repo, &source.url)?;
                run(
                    self.pr_fetch_command_for(&pr.head_repo).args([
                        "--",
                        &source.url,
                        &format!("refs/heads/{}:{source_ref}", pr.head_ref),
                    ]),
                    "fetch only the PR source branch into a private ref",
                )?;
            }
            ensure!(
                self.git_ref_target(&source_ref)?.as_deref() == Some(pr.head_sha.as_str()),
                "PR source branch does not match the pinned PR head; resolve the PR again"
            );
            imported_refs.push((source_ref, pr.head_sha.clone()));
            self.check_source_tracking(pr, source)?;
        }
        self.merge_base(pr)?;
        ensure!(
            self.pinned_base_ref(pr)? == base_ref,
            "PR base branch changed during fetch; resolve the PR again"
        );
        // Local refs work in both colocated and non-colocated jj stores. Untracked
        // remote refs would make the PR immutable under jj's default configuration.
        // A global import also merges already-tracked refs, regardless of auto-track
        // and abandonment settings. Recheck after transport, allowing only our exact refs.
        self.import_pr_refs(
            &imported_refs,
            "import the fetched PR into jj without updating the working copy",
        )?;
        ensure!(
            self.source_remote(pr)? == source,
            "PR source remote changed during fetch; retry"
        );
        if let Some(source) = &source {
            self.track_source(pr, source)?;
        }
        self.commit_state(&pr.head_sha)?;
        ensure!(
            self.checkout_commit()? == before,
            "jj @ changed during fetch; inspect the workspace before opening the PR"
        );
        if cached_base.is_none() {
            // Keep the first foreground open warm too, so returning to it does not
            // fetch again. Another worker may have published the same cache meanwhile.
            let cache_refs: Vec<_> = imported_refs
                .iter()
                .map(|(reference, sha)| {
                    (
                        format!(
                            "{cache_namespace}/{}",
                            reference.rsplit('/').next().unwrap()
                        ),
                        sha.clone(),
                    )
                })
                .collect();
            let _ = self.publish_prefetched_refs(&cache_refs);
        }
        Ok(())
    }

    /// Fetch and import all missing PRs in a review stack in a single batched `git fetch`
    /// and a single `jj git import`. PRs whose pinned head and base commits are already
    /// locally available in Git and `jj` are skipped without any network or import work.
    pub fn fetch_review_stack_prs(&self, entries: &[(&PullRequest, &str)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut missing: Vec<(&PullRequest, &str)> = Vec::new();
        for &(pr, base_ref) in entries {
            self.check_identity(pr)?;
            validate_bookmark(base_ref)?;
            let locally_available = self.has_git_commit(&pr.head_sha)
                && self.has_git_commit(&pr.base_sha)
                && self.merge_base(pr).is_ok()
                && self.commit_state(&pr.head_sha).is_ok();
            if !locally_available {
                missing.push((pr, base_ref));
            }
        }
        if missing.is_empty() {
            return Ok(());
        }

        let before = self.checkout_commit()?;
        self.check_import_refs(&[])?;
        let url = format!("https://{}/{}.git", self.host, self.repo);
        self.check_transport_url(&self.repo, &url)?;
        let token = transport_token(&self.git_dir)?;
        let namespace = token
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .context("Invalid transport token")?;

        let namespace_prefix = format!("refs/heads/zed-pr-review/{namespace}");
        let existing = run(
            self.git_command()
                .args(["for-each-ref", "--format=%(refname)", &namespace_prefix]),
            "verify that the PR fetch namespace is unused",
        )?;
        ensure!(
            existing.is_empty(),
            "PR fetch namespace already exists; no refs were overwritten, retry"
        );

        let shallow = text(run(
            self.git_command()
                .args(["rev-parse", "--is-shallow-repository"]),
            "inspect repository history depth",
        )?)?;
        let mut fetch = self.pr_fetch_command_for(&self.repo);
        if shallow.trim() == "true" {
            fetch.arg("--unshallow");
        }
        fetch.args(["--", &url]);

        let mut fetched_prs: Vec<(&PullRequest, &str, String)> = Vec::with_capacity(missing.len());
        let mut unique_bases: BTreeMap<&str, String> = BTreeMap::new();
        let mut temp_refs: Vec<String> = Vec::new();

        for (pr, base_ref) in &missing {
            let head_ref = format!("{namespace_prefix}/pr-{}-head", pr.number);
            fetch.arg(format!("refs/pull/{}/head:{head_ref}", pr.number));
            temp_refs.push(head_ref.clone());
            fetched_prs.push((pr, base_ref, head_ref));

            if !unique_bases.contains_key(base_ref) {
                let idx = unique_bases.len();
                let fetched_base = format!("{namespace_prefix}/base-{idx}");
                fetch.arg(format!("refs/heads/{base_ref}:{fetched_base}"));
                temp_refs.push(fetched_base.clone());
                unique_bases.insert(base_ref, fetched_base);
            }
        }

        run(
            &mut fetch,
            "fetch the pinned PR stack and base history (check gh authentication)",
        )?;

        let verify_and_import = (|| -> Result<()> {
            let mut resolved_bases: BTreeMap<&str, (String, String)> = BTreeMap::new();
            for (base_ref, fetched_base) in &unique_bases {
                let actual_base = self
                    .git_ref_target(fetched_base)?
                    .with_context(|| format!("Fetched PR base ref {base_ref} is missing"))?;
                resolved_bases.insert(base_ref, (fetched_base.clone(), actual_base));
            }

            let mut imported_refs: Vec<(String, String)> =
                Vec::with_capacity(fetched_prs.len() + resolved_bases.len());
            for (pr, base_ref, head_ref) in &fetched_prs {
                let actual_head = self
                    .git_ref_target(head_ref)?
                    .with_context(|| format!("Fetched PR #{} head ref is missing", pr.number))?;
                ensure!(
                    actual_head.eq_ignore_ascii_case(&pr.head_sha),
                    "PR #{} head moved during fetch: expected {}, fetched {}. Resolve the PR again before opening it",
                    pr.number,
                    pr.head_sha,
                    actual_head
                );
                let (_, actual_base) = &resolved_bases[base_ref];
                self.check_base_history(pr, base_ref, actual_base)?;
                self.merge_base(pr)?;
                imported_refs.push((head_ref.clone(), pr.head_sha.clone()));
            }
            for (fetched_base, actual_base) in resolved_bases.values() {
                imported_refs.push((fetched_base.clone(), actual_base.clone()));
            }

            self.import_pr_refs(
                &imported_refs,
                "import the fetched PR stack into jj without updating the working copy",
            )?;
            Ok(())
        })();

        if let Err(error) = verify_and_import {
            let delete_input: String = temp_refs
                .iter()
                .map(|reference| format!("delete {reference}\n"))
                .collect();
            let _ = run_with_input(
                self.git_command().args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "update-ref",
                    "--no-deref",
                    "--stdin",
                ]),
                delete_input.as_bytes(),
                "clean up unimported temporary PR fetch refs",
            );
            return Err(error);
        }

        for (pr, _, _) in &fetched_prs {
            self.commit_state(&pr.head_sha)?;
        }
        ensure!(
            self.checkout_commit()? == before,
            "jj @ changed during fetch; inspect the workspace before opening the PR"
        );
        Ok(())
    }

    fn has_git_commit(&self, sha: &str) -> bool {
        self.git_command()
            .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn check_base_history(
        &self,
        pr: &PullRequest,
        base_ref: &str,
        actual_base: &str,
    ) -> Result<()> {
        if !actual_base.eq_ignore_ascii_case(&pr.base_sha) {
            // GitHub's PR base SHA can lag behind the branch tip. Fetching the
            // branch supplies its history; it must not change our pinned diff.
            let ancestor = self
                .git_command()
                .args(["merge-base", "--is-ancestor", &pr.base_sha, actual_base])
                .output()
                .context("Cannot check the fetched base history")?;
            ensure!(
                ancestor.status.code() != Some(1),
                "Fetched base branch {base_ref} at {actual_base} does not contain pinned PR base {}. The branch was rewound or diverged; resolve the PR again before opening it",
                pr.base_sha
            );
            successful_output(
                ancestor,
                "check that the fetched base contains the pinned commit",
            )
            .with_context(|| {
                format!(
                    "Cannot verify pinned PR base {} against fetched {base_ref} at {actual_base}",
                    pr.base_sha
                )
            })?;
        }
        Ok(())
    }

    fn source_remote(&self, pr: &PullRequest) -> Result<Option<SourceRemote>> {
        validate_repo(&pr.head_repo)?;
        validate_bookmark(&pr.head_ref)?;
        let Some(bytes) = run_allow_exit_1(
            self.git_command()
                .args(["config", "--null", "--get-regexp", r"^remote\..*\.url$"]),
            "list configured Git remote URLs",
        )?
        else {
            return Ok(None);
        };
        let mut remotes: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for entry in bytes.split(|&b| b == 0).filter(|entry| !entry.is_empty()) {
            let entry =
                std::str::from_utf8(entry).context("Configured Git remote URL must be UTF-8")?;
            let (key, url) = entry
                .split_once('\n')
                .context("Unexpected git config output for remote URLs")?;
            let Some(name) = key
                .strip_prefix("remote.")
                .and_then(|rest| rest.strip_suffix(".url"))
            else {
                continue;
            };
            remotes
                .entry(name.to_owned())
                .or_default()
                .push(url.to_owned());
        }
        let mut matches = Vec::new();
        for (name, urls) in remotes {
            if !urls.iter().any(|url| source_url_matches(url, pr)) {
                continue;
            }
            ensure!(
                urls.len() == 1,
                "Source remote {name} has multiple URLs; choose one manually"
            );
            validate_bookmark(&name)?;
            ensure!(
                !name.contains(['/', '@']) && name != "git",
                "Unsupported source remote name: {name}"
            );
            matches.push(SourceRemote {
                name,
                // Remote configuration establishes identity, never the transport or refspec.
                url: format!("https://{}/{}.git", self.host, pr.head_repo),
            });
        }
        ensure!(
            matches.len() <= 1,
            "Multiple remotes match the PR source repository; select tracking manually"
        );
        Ok(matches.pop())
    }

    fn source_bookmarks(&self, branch: &str) -> Result<Vec<SourceBookmark>> {
        let listing = text(run(
            jj_command(&self.root).args([
                "bookmark", "list", "--all-remotes", &format!("exact:{}", serde_json::to_string(branch)?), "-T",
                r#"json(remote) ++ "\t" ++ conflict ++ "\t" ++ if(normal_target, normal_target.commit_id()) ++ "\t" ++ tracked ++ "\n""#,
            ]),
            "inspect local and remote source bookmarks without snapshotting",
        )?)?;
        listing
            .lines()
            .map(|line| {
                let fields: Vec<_> = line.split('\t').collect();
                ensure!(fields.len() == 4, "Unexpected jj source bookmark state");
                ensure!(
                    fields[1] == "false",
                    "Source bookmark {branch} is conflicted; resolve it manually"
                );
                ensure!(
                    matches!(fields[3], "true" | "false"),
                    "Unexpected jj tracking state"
                );
                let target = if fields[2].is_empty() {
                    None
                } else {
                    validate_sha(fields[2])?;
                    Some(fields[2].to_owned())
                };
                Ok(SourceBookmark {
                    remote: serde_json::from_str::<Option<String>>(fields[0])?.unwrap_or_default(),
                    target,
                    tracked: fields[3] == "true",
                })
            })
            .collect()
    }

    fn git_ref_target(&self, reference: &str) -> Result<Option<String>> {
        let refs = text(run(
            self.git_command().args([
                "for-each-ref",
                "--format=%(refname)%09%(objectname)%09%(symref)",
                reference,
            ]),
            "inspect the exact Git ref",
        )?)?;
        for line in refs.lines() {
            let fields: Vec<_> = line.split('\t').collect();
            ensure!(fields.len() == 3, "Unexpected Git ref state");
            if fields[0] == reference {
                ensure!(
                    fields[2].is_empty(),
                    "Refusing symbolic source ref {reference}"
                );
                validate_sha(fields[1])?;
                return Ok(Some(fields[1].to_owned()));
            }
        }
        // for-each-ref omits dangling symbolic refs. They still occupy the name
        // and must not be mistaken for an unused destination.
        let symbolic = self
            .git_command()
            .args(["symbolic-ref", "--quiet", reference])
            .output()?;
        ensure!(
            !symbolic.status.success(),
            "Refusing symbolic source ref {reference}"
        );
        ensure!(
            symbolic.status.code() == Some(1),
            "Cannot inspect source ref {reference}"
        );
        Ok(None)
    }

    fn check_source_tracking(
        &self,
        pr: &PullRequest,
        source: &SourceRemote,
    ) -> Result<Option<String>> {
        let bookmarks = self.source_bookmarks(&pr.head_ref)?;
        let local = bookmarks
            .iter()
            .find(|b| b.remote.is_empty())
            .and_then(|b| b.target.as_deref());
        let remote = bookmarks.iter().find(|b| b.remote == source.name);
        let old = remote.and_then(|b| b.target.as_deref());
        let tracked = remote.is_some_and(|b| b.tracked);
        ensure!(
            !bookmarks.iter().any(|b| b.tracked
                && !b.remote.is_empty()
                && b.remote != "git"
                && b.remote != source.name),
            "Source bookmark {} already tracks another remote; resolve tracking manually",
            pr.head_ref
        );
        let git_local = self.git_ref_target(&format!("refs/heads/{}", pr.head_ref))?;
        if let Some(imported) = bookmarks.iter().find(|b| b.remote == "git") {
            ensure!(
                git_local.as_deref() == imported.target.as_deref(),
                "Source bookmark has pending Git changes; import and resolve them manually"
            );
        }
        ensure!(
            git_local
                .as_deref()
                .is_none_or(|target| Some(target) == local),
            "Source bookmark has pending Git changes; import and resolve them manually"
        );
        ensure!(
            self.git_ref_target(&format!("refs/remotes/{}/{}", source.name, pr.head_ref))?
                .as_deref()
                == old,
            "Source remote ref has pending Git changes; import and resolve them manually"
        );
        ensure!(
            !tracked || local.is_some(),
            "Source bookmark was deleted locally; restore it manually before tracking"
        );
        ensure!(
            local.is_none() || local == Some(pr.head_sha.as_str()) || (tracked && local == old),
            "Local source bookmark {} differs from the pinned head; resolve it manually",
            pr.head_ref
        );
        Ok(old.map(str::to_owned))
    }

    /// Refuse pending Git changes before a global import can move any user bookmark.
    /// Compare imported Git state (including @git), not local jj targets: local edits
    /// and unexported bookmarks are valid and must not be mistaken for Git changes.
    fn check_import_refs(&self, allowed: &[(String, String)]) -> Result<()> {
        let mut imported = BTreeMap::new();
        for kind in ["bookmark", "tag"] {
            let listing = text(run(
                jj_command(&self.root).args([
                    kind, "list", "--all-remotes", "-T",
                    r#"if(remote, json(name) ++ "\t" ++ json(remote) ++ "\t" ++ conflict ++ "\t" ++ if(normal_target, normal_target.commit_id()) ++ "\n")"#,
                ]),
                "inspect jj's imported Git refs without snapshotting",
            )?)?;
            for line in listing.lines() {
                let fields: Vec<_> = line.split('\t').collect();
                ensure!(fields.len() == 4, "Unexpected imported jj ref state");
                let name: String = serde_json::from_str(fields[0])?;
                let remote: String = serde_json::from_str(fields[1])?;
                let reference = match (kind, remote.as_str()) {
                    ("bookmark", "git") => format!("refs/heads/{name}"),
                    ("bookmark", _) => format!("refs/remotes/{remote}/{name}"),
                    ("tag", "git") => format!("refs/tags/{name}"),
                    // Other jj remote tags aren't imported from Git's local tag refs.
                    _ => continue,
                };
                ensure!(
                    fields[2] == "false",
                    "Imported Git ref {reference} is conflicted; resolve it manually before fetching a PR"
                );
                if !fields[3].is_empty() {
                    validate_sha(fields[3])?;
                    ensure!(
                        imported.insert(reference, fields[3].to_owned()).is_none(),
                        "Duplicate imported Git ref"
                    );
                }
            }
        }
        let listing = text(run(
            self.git_command().args([
                "for-each-ref",
                "--format=%(refname)%09%(objectname)%09%(objecttype)%09%(symref)%09%(*objectname)%09%(*objecttype)",
                "refs/heads/",
                "refs/remotes/",
                "refs/tags/",
            ]),
            "inspect all Git refs that a global jj import could apply",
        )?)?;
        let mut actual = BTreeMap::new();
        for line in listing.lines() {
            let fields: Vec<_> = line.split('\t').collect();
            ensure!(fields.len() == 6, "Unexpected Git ref state before import");
            let reference = fields[0];
            // Git's remote default-branch pointer is not a jj remote bookmark.
            if reference.starts_with("refs/remotes/") && reference.ends_with("/HEAD") {
                continue;
            }
            ensure!(
                fields[3].is_empty(),
                "Refusing symbolic source ref {reference} during PR import"
            );
            let target = match fields[2] {
                "commit" => fields[1].to_owned(),
                "tag" if fields[5] == "commit" && !fields[4].is_empty() => fields[4].to_owned(),
                "tag" => text(run(
                    self.git_command().args([
                        "rev-parse",
                        "--verify",
                        &format!("{reference}^{{commit}}"),
                    ]),
                    "resolve an annotated Git tag before import",
                )?)?
                .trim()
                .to_owned(),
                _ => bail!(
                    "Git ref {reference} does not resolve to a commit; cannot safely import it"
                ),
            };
            validate_sha(&target)?;
            actual.insert(reference.to_owned(), target);
        }
        for (reference, target) in allowed {
            ensure!(
                actual.get(reference) == Some(target),
                "Verified PR ref {reference} changed before import; retry"
            );
            actual.remove(reference);
            imported.remove(reference);
        }
        for reference in imported.keys().chain(actual.keys()) {
            ensure!(
                imported.get(reference) == actual.get(reference),
                "Git ref {reference} has pending Git changes; import and resolve them manually before fetching a PR"
            );
        }
        Ok(())
    }

    fn import_pr_refs(&self, allowed: &[(String, String)], operation: &str) -> Result<()> {
        let mut command = self.transport_jj_command()?;
        // This is a preflight, not a rollback. As with checkout, callers must serialize
        // repository operations; do not run Git/jj concurrently with the check/import.
        self.check_import_refs(allowed)?;
        run(command.args(["git", "import"]), operation)?;
        Ok(())
    }

    fn transport_jj_command(&self) -> Result<Command> {
        let mut command = jj_command(&self.root);
        command.args([
            "--config",
            "git.abandon-unreachable-commits=false",
            "--config",
            "git.auto-local-bookmark=false",
            "--config",
            "git.record-synthetic-predecessors=false",
        ]);
        // The legacy global switch does not disable modern per-remote auto-tracking.
        // Override effective rules for this command only, including unrelated remotes
        // whose refs may already be pending import. An empty exact name matches no ref.
        let keys = text(run(
            jj_command(&self.root).args(["config", "list", "remotes", "-T", "name ++ \"\\n\""]),
            "inspect automatic bookmark tracking rules",
        )?)?;
        for key in keys.lines().filter(|key| {
            key.ends_with(".auto-track-bookmarks") || key.ends_with(".auto-track-created-bookmarks")
        }) {
            command.args(["--config", &format!("{key}='exact:\"\"'")]);
        }
        Ok(command)
    }

    fn track_source(&self, pr: &PullRequest, source: &SourceRemote) -> Result<()> {
        let old = self.check_source_tracking(pr, source)?;
        let reference = format!("refs/remotes/{}/{}", source.name, pr.head_ref);
        self.check_import_refs(&[])?;
        // Compare-and-swap, without dereferencing symbolic refs or running user hooks.
        // Never publish an unverified branch tip under the configured remote's name.
        run(
            self.git_command().args([
                "-c",
                "core.hooksPath=/dev/null",
                "update-ref",
                "--no-deref",
                &reference,
                &pr.head_sha,
                old.as_deref().unwrap_or(""),
            ]),
            "record the verified source branch without overwriting a concurrent ref update",
        )?;
        self.import_pr_refs(
            &[(reference, pr.head_sha.clone())],
            "import the verified source branch",
        )?;
        let bookmarks = self.source_bookmarks(&pr.head_ref)?;
        ensure!(
            bookmarks
                .iter()
                .filter(|b| b.remote.is_empty())
                .all(|b| b.target.as_deref() == Some(pr.head_sha.as_str())),
            "Local source bookmark changed during import; resolve it manually"
        );
        run(
            self.transport_jj_command()?.args([
                "bookmark",
                "track",
                &format!("exact:{}", serde_json::to_string(&pr.head_ref)?),
                "--remote",
                &format!("exact:{}", serde_json::to_string(&source.name)?),
            ]),
            "track only the verified PR source branch",
        )?;
        let bookmarks = self.source_bookmarks(&pr.head_ref)?;
        ensure!(
            bookmarks
                .iter()
                .any(|b| b.remote.is_empty() && b.target.as_deref() == Some(pr.head_sha.as_str()))
                && bookmarks.iter().any(|b| b.remote == source.name
                    && b.tracked
                    && b.target.as_deref() == Some(pr.head_sha.as_str())),
            "Source tracking did not resolve to the pinned PR head; inspect bookmarks manually"
        );
        Ok(())
    }

    fn check_transport_url(&self, repo: &str, url: &str) -> Result<()> {
        // Reject URL rewrites rather than letting local configuration redirect credentials
        // or turn an HTTPS fetch into a local/SSH/external-helper operation.
        let actual_url = text(run(
            self.fetch_command_for(repo)
                .args(["ls-remote", "--get-url", url]),
            "check the GitHub transport URL",
        )?)?;
        ensure!(
            actual_url.trim() == url,
            "Git URL rewriting is not supported for PR fetches"
        );
        Ok(())
    }

    pub(super) fn pr_fetch_command_for(&self, repo: &str) -> Command {
        let mut command = self.fetch_command_for(repo);
        command.args([
            "fetch",
            "--atomic",
            "--no-tags",
            "--no-prune",
            "--no-prune-tags",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
            "--no-write-commit-graph",
            "--no-write-fetch-head",
            "--refmap=",
            "--no-filter",
        ]);
        command
    }

    fn fetch_command_for(&self, repo: &str) -> Command {
        let mut command = self.git_command();
        command
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "credential.helper=",
                "-c",
                &format!(
                    "credential.https://{}.helper=!gh auth git-credential",
                    self.host
                ),
                "-c",
                "credential.interactive=false",
                "-c",
                "http.followRedirects=false",
                "-c",
                &format!(
                    "http.https://{}/{}.git.followRedirects=false",
                    self.host, repo
                ),
                "-c",
                "protocol.allow=never",
                "-c",
                "protocol.https.allow=always",
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
            ])
            .env("GIT_ALLOW_PROTOCOL", "https")
            .env("GH_HOST", &self.host)
            .env("GH_PROMPT_DISABLED", "1")
            // GIT_TERMINAL_PROMPT=0 does not disable askpass. An explicit empty
            // value also prevents fallback to core.askPass or SSH_ASKPASS.
            .env("GIT_ASKPASS", "")
            .env_remove("GH_REPO")
            .env_remove("GH_DEBUG");
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::parse::{Target, map_pr};
    use serde_json::{Value, json};
    use std::path::PathBuf;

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
    fn prefetch_key_uses_transport_identity_not_cosmetic_fields() -> Result<()> {
        let client = client();
        let pr = map_pr(&pull_json(), &target(), 42, "reviewer")?;
        let key = client.prefetch_namespace(&pr, "main", None)?;
        let mut cosmetic = pr.clone();
        cosmetic.title = "New title".into();
        cosmetic.reviewer = "another-reviewer".into();
        assert_eq!(client.prefetch_namespace(&cosmetic, "main", None)?, key);
        for field in ["number", "head", "base", "source-repo", "source-ref"] {
            let mut changed = pr.clone();
            match field {
                "number" => changed.number += 1,
                "head" => changed.head_sha = BASE.into(),
                "base" => changed.base_sha = HEAD.into(),
                "source-repo" => changed.head_repo = "another/project".into(),
                "source-ref" => changed.head_ref = "another/branch".into(),
                _ => unreachable!(),
            }
            assert_ne!(
                client.prefetch_namespace(&changed, "main", None)?,
                key,
                "{field}"
            );
        }
        assert_ne!(client.prefetch_namespace(&pr, "release", None)?, key);
        for (host, repo) in [
            ("github.example", "upstream/project"),
            ("github.com", "other/project"),
        ] {
            let mut changed = client.clone();
            changed.host = host.into();
            changed.repo = repo.into();
            assert_ne!(changed.prefetch_namespace(&pr, "main", None)?, key);
        }
        let mut source = SourceRemote {
            name: "origin".into(),
            url: "https://github.com/contributor/project.git".into(),
        };
        let with_source = client.prefetch_namespace(&pr, "main", Some(&source))?;
        assert_ne!(with_source, key);
        source.name = "renamed".into();
        assert_ne!(
            client.prefetch_namespace(&pr, "main", Some(&source))?,
            with_source
        );
        source.name = "origin".into();
        source.url = "https://github.example/contributor/project.git".into();
        assert_ne!(
            client.prefetch_namespace(&pr, "main", Some(&source))?,
            with_source
        );
        Ok(())
    }

    #[test]
    fn prefetch_transport_disables_terminal_gh_and_askpass_prompts() {
        let client = client();
        for repo in [client.repo.as_str(), "contributor/project"] {
            let command = client.pr_fetch_command_for(repo);
            for (name, value) in [
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_ASKPASS", ""),
                ("GH_PROMPT_DISABLED", "1"),
                ("GH_HOST", "github.com"),
                ("GIT_ALLOW_PROTOCOL", "https"),
            ] {
                assert!(
                    command
                        .get_envs()
                        .any(|(key, val)| key == name && val == Some(std::ffi::OsStr::new(value))),
                    "{name}"
                );
            }
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            for config in [
                "credential.interactive=false",
                "credential.helper=",
                "credential.https://github.com.helper=!gh auth git-credential",
            ] {
                assert!(
                    args.windows(2).any(|pair| pair == ["-c", config]),
                    "{config}"
                );
            }
        }
    }
}
