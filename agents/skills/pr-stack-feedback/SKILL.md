---
name: pr-stack-feedback
description: Inspect, triage, and draft local replies to GitHub review feedback (inline threads and top-level review summaries) on your own stacked jj PRs via zed-pr-review. Use when asked to check PR feedback, respond to review comments, or address reviewer feedback on your own stack. Strictly local only on GitHub; never publishes, pushes, or resolves threads on GitHub.
---

# Handle review feedback on your own PR stack (local only)

This skill inspects GitHub review feedback on your own `jj` PR stack through `zed-pr-review` and drafts local replies.

Invoke the CLI using `~/.config/zed/zed-pr-review/target/release/zed-pr-review` (or `zed-pr-review` when it is on `PATH`).

## Hard local-only safety boundary

All GitHub interactions are **strictly local only**, with no exceptions:

- **Never** run `feedback publish`, `finish`, `push`, `jj git push`, or any `gh` command that posts comments or replies, submits reviews, or resolves threads on GitHub.
- **Never** edit `scratch/zed-pr-review/feedback/**` directly. Always write through `zed-pr-review` so file locks and atomic writes stay intact.
- **Never** edit or delete pre-existing human-written draft replies (`staged_reply` is non-null and `staged_reply_agent` is `false`) unless the user explicitly asks you to revise them.
- **Always** pass `--agent` when drafting replies, and pass raw Markdown (do not manually wrap in `>` or add `\- an agent`). The CLI stores an `agent` flag locally so the user sees an `[agent]` badge in `Ctrl-Shift-F`, and deterministically renders the blockquote plus `\- an agent` signature when the user publishes to GitHub.
- **Never** run `git` in a `jj` repository, including read-only commands such as `git show`, `git diff`, `git log`, `git status`, or `git rev-parse`. Check whether a `.jj` directory exists at the repository root. When `.jj` is present, use `zed-pr-review` and `jj` commands instead of `git`.
- **Workspace boundary**:
  - By default (when asked to inspect, triage, or draft replies), do **not** move or modify the user's `jj` working copy (`@`) or edit repository files. Use read-only `JJ_PAGER=cat jj --ignore-working-copy file show -r <change_id> <path>`, `diff -r <change_id>`, and `log -r <revset>`.
  - Only edit code or `jj` revisions when the user explicitly asks you to fix or address the feedback in code — and even then, still never push or publish to GitHub.
- **Pass these rules into every subagent prompt.** Subagents do not see this skill file or earlier conversation turns. Whenever you delegate feedback analysis or reply drafting to subagents, tell each subagent explicitly:
  - whether this is a `jj` repository, and if so, **never** run any `git` command,
  - whether it is read-only on `@` (default) or permitted to edit a specific revision, and
  - to obey the local-only GitHub boundary (never publish, push, or resolve on GitHub; never edit `scratch/zed-pr-review/**` directly; always pass `--agent`).

---

## Workflow

1. **Fetch and read all feedback (top-level review summaries and inline threads)**
   Run:

   ```sh
   ~/.config/zed/zed-pr-review/target/release/zed-pr-review feedback list --json
   ```

   - If `@` is not currently on the target stack (for example, `@` is on `main` or a `review/pr-*` revision), target the stack explicitly without moving `@`:
     - `feedback list --revset "<REVSET>" --json`
     - `feedback list --pr <N> --json`
   - The JSON object has two arrays:
     - `reviews`: non-empty top-level GitHub review summaries (`bookmark`, `change_id`, `commit_id`, `pr_number`, `pr_url`, `head_sha`, and `review` with `id`, `author`, `state`, `body`, `submitted_at`, `url`), including PRs with zero inline threads.
     - `threads`: inline review threads (`index`, `bookmark`, `change_id`, `commit_id`, `pr_number`, `pr_url`, `head_sha`, `thread` with `id`, `path`, `line`, `original_line`, `is_outdated`, `is_resolved`, and `comments`, plus `staged_reply`, `staged_reply_agent`, and `staged_resolve`).
   - Use `feedback list --cached --json` if you only need to re-read local state after an earlier fetch.

2. **Inspect full thread context and local vs. pushed state**
   For each unresolved thread and top-level review summary:
   - Read the entire `thread.comments` list, not just the first comment.
   - Check `is_outdated` threads carefully against the current file at `<change_id>` to see whether the concern was already addressed or still applies.
   - Inspect the relevant file and diff with read-only `jj` (never `git` in a `jj` repo):
     ```sh
     JJ_PAGER=cat jj --ignore-working-copy file show -r <change_id> <path>
     JJ_PAGER=cat jj --ignore-working-copy diff -r <change_id>
     ```
   - Compare `commit_id` (local) against `head_sha` (remote on GitHub) directly from the JSON output. If they differ, local fixes have not been pushed yet — remember that `feedback publish` blocks on unpushed bookmarks until pushed with `Ctrl-Shift-P`.
   - Check `staged_reply` in the JSON output. If a human-written local draft reply already exists (`staged_reply` is non-null and `staged_reply_agent` is `false`), preserve it unless the user explicitly asked to revise it.

3. **Draft local replies (and edit code only if explicitly asked)**
   - Write concise, accurate replies that directly answer the reviewer's question or describe verified changes.
   - If a review comment requires a code change that has not been made yet (and the user did not ask you to edit code), do **not** claim it is fixed; flag it clearly in your final summary (and either skip drafting a premature reply or draft an honest clarifying reply if appropriate).
   - Stage each reply locally with `--agent`:
     ```sh
     ~/.config/zed/zed-pr-review/target/release/zed-pr-review feedback reply \
       --agent \
       --pr <N> \
       --thread <THREAD_ID> \
       --body "<RAW MARKDOWN>"
     ```
     For multi-line Markdown or code blocks, prefer `--body-file <PATH>` or `--body -` (reading from stdin).
   - Re-running `feedback reply --agent --pr <N> --thread <THREAD_ID>` replaces an existing agent-authored draft reply. To remove a staged reply/resolve when asked, run `feedback clear <INDEX>`.
   - Do not auto-resolve threads on GitHub. Only stage local resolution intent (`feedback resolve <INDEX>`) if the user explicitly asks for it.

---

## Final summary

End every run with a concise summary for the user:

1. A table of PRs inspected (PR number, bookmark, top-level review count, unresolved thread count, drafted replies, and whether local commits differ from remote `head_sha`).
2. A compact list of staged replies (`PR #N path:line — 1-line summary`).
3. Any top-level review summaries that need attention, any threads that still require code changes before replying, and a reminder to push with `Ctrl-Shift-P` if local fixes are unpushed.
4. A short reminder that all drafts are saved locally only and nothing was posted to GitHub; the user can review them in `Ctrl-Shift-F` and publish via `Ctrl-Shift-X`.
