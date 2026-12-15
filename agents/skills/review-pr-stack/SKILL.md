---
name: review-pr-stack
description: Review an open zed-pr-review PR stack and draft local inline comments. Use when asked to review a PR stack or draft PR review comments. Strictly local only; never publishes, submits, approves, or requests changes on GitHub. (For responding to feedback on your own stack, use pr-stack-feedback.)
---

# Review a PR stack (local only)

This skill walks an open `zed-pr-review` PR stack from bottom to top and drafts local inline review comments through `zed-pr-review`.

For reading and responding to review feedback on your own stacked PRs, use the `pr-stack-feedback` skill instead.

Invoke the CLI using `~/.config/zed/zed-pr-review/target/release/zed-pr-review` (or `zed-pr-review` when it is on `PATH`).

## Hard local-only safety boundary

This workflow is **strictly local only**, with no exceptions:

- **Never** run `submit-comment`, `approve`, `request-changes`, `finish`, `close`, or any `gh` command that posts comments or reviews on GitHub.
- **Never** edit `scratch/zed-pr-review/**/draft.json` directly. Always write through `zed-pr-review` so file locks, atomic writes, blob checks, and hunk validation stay intact.
- **Never** edit or delete pre-existing human-written draft comments unless the user explicitly asks you to revise them.
- **Always** pass `--agent` when drafting comments, and pass raw Markdown (do not manually wrap in `>` or add `\- an agent`). The CLI stores an `agent` flag locally so the user sees an `[agent]` badge in `Ctrl-Shift-F`, and deterministically renders the blockquote plus `\- an agent` signature when the user publishes to GitHub.
- **Never** run `git` in a `jj` repository, including read-only commands such as `git show`, `git diff`, `git log`, `git status`, or `git rev-parse`. Check whether a `.jj` directory exists at the repository root. When `.jj` is present, use `zed-pr-review` and read-only `jj` commands (`JJ_PAGER=cat jj --ignore-working-copy file show`, `diff`, `log`, or `file list`) instead of `git`.
- **Never** move or modify the user's `jj` working copy (`@`). Inspect files, diffs, or history at specific revisions with `JJ_PAGER=cat jj --ignore-working-copy file show -r <change_id> <path>`, `JJ_PAGER=cat jj --ignore-working-copy diff -r <change_id>`, or `JJ_PAGER=cat jj --ignore-working-copy log -r <revset>`.
- **Pass these rules into every subagent prompt.** Subagents do not see this skill file or earlier conversation turns. Whenever you delegate PR reviews or diff inspection to subagents, tell each subagent explicitly:
  - whether this is a `jj` repository, and if so, **never** run any `git` command and **never** modify `@`,
  - to use `zed-pr-review` and `JJ_PAGER=cat jj --ignore-working-copy ...` for all repository inspection, and
  - to obey the local-only boundary (never publish or submit on GitHub; never edit `scratch/zed-pr-review/**` directly; always pass `--agent`).

---

## Workflow

1. **Inspect the active review stack**
   Run:

   ```sh
   ~/.config/zed/zed-pr-review/target/release/zed-pr-review review-info --json
   ```
   - This returns every PR in the active review stack in bottom-to-top order with `number`, `title`, `url`, `bookmark`, `change_id`, `head_sha`, `base_sha`, `files`, `draft_comment_count`, `submitted_state`, and `is_current`.
   - If the list is empty, ask the user to open the PR stack with `Ctrl-Shift-G`. Only run `zed-pr-review open --pr <N>` if the user explicitly provided a PR number or URL and asked you to open it.

2. **Walk the stack from bottom to top**
   For each PR in bottom-to-top order:
   - Check existing local draft comments first so you preserve human-written comments and avoid duplicates:
     ```sh
     ~/.config/zed/zed-pr-review/target/release/zed-pr-review list --pr <N> --json
     ```
   - Read the PR's cached diff without changing `@` or hitting GitHub:
     ```sh
     ~/.config/zed/zed-pr-review/target/release/zed-pr-review diff --pr <N>
     ```
     Use `--file <REPO_RELATIVE_PATH>` to narrow to one file when a diff is large.
   - Read surrounding file context at the PR's revision when needed (in a `jj` repository, do not use `git show` or `git diff` with `head_sha` or `base_sha`):
     ```sh
     JJ_PAGER=cat jj --ignore-working-copy file show -r <change_id> <path>
     ```

3. **Draft high-signal inline comments**
   - Focus on real bugs, logic errors, edge cases, security or data-integrity issues, and non-obvious design flaws.
   - Avoid style nitpicks, formatting remarks, or restating what the diff already shows.
   - Target valid 1-based RIGHT-side line numbers inside a single diff hunk. Do not force comments onto unchanged or deleted-only lines; note those findings in the final summary instead.
   - Save each comment locally with `--agent`:
     ```sh
     ~/.config/zed/zed-pr-review/target/release/zed-pr-review comment \
       --agent \
       --pr <N> \
       --path <REPO_RELATIVE_PATH> \
       --start-line <START> \
       --line <END> \
       --body "<RAW MARKDOWN>"
     ```
     For multi-line Markdown or code blocks, prefer `--body-file <PATH>` or `--body -` (reading from stdin) to avoid shell-quoting issues. Omit `--start-line` for single-line comments.
   - To revise or delete an existing agent-authored draft comment (or a human comment when the user explicitly asks), use `edit` or `remove` with `--pr <N>` and the 1-based index from `list --pr <N> --json`:
     ```sh
     ~/.config/zed/zed-pr-review/target/release/zed-pr-review edit \
       --agent \
       --pr <N> \
       <INDEX> \
       --body "<RAW MARKDOWN>"
     ~/.config/zed/zed-pr-review/target/release/zed-pr-review remove --pr <N> <INDEX>
     ```
     `edit` also accepts `--body-file <PATH>` and `--body -` (reading from stdin).

---

## Final summary

End every run with a concise summary for the user:

1. A table of PRs inspected (PR number, bookmark/title, and count of drafted comments).
2. A compact list of drafted inline comments (`PR #N path:line — 1-line summary`).
3. Any out-of-hunk observations that could not be attached inline.
4. A short reminder that all drafts are saved locally only and nothing was posted to GitHub; the user can review them in `Ctrl-Shift-F` and submit via `Ctrl-Shift-X`.
