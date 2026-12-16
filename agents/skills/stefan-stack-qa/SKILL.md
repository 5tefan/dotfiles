---
name: stefan-stack-qa
description: Stefan's QA process for a stack of jj revisions. It builds and serves each revision on its own, seeds realistic data, and captures 1440×900 screenshots per bookmark into scratch/<name>/<bookmark>/. It writes STACK.md (how each revision fits the stack), CATALOG.md (one plain-English caption per image, used verbatim in PR test plans), HTML renderings of both (STACK.html and CATALOG.html), and a report of findings. Use when asked for QA screenshots, a QA report, PR test-plan images or captions, or to check a stack's UI revision by revision.
---

# Stefan's stack QA

The output is a set of artefacts Stefan attaches to PRs. Each screenshot must
show exactly what its own revision adds, nothing from PRs above it. Follow
`stefan-stack-dev` for jj and editing rules. This skill covers the QA process
itself.

## Output layout

```
scratch/<name>/
  STACK.md                 # every revision in the stack, how it fits
  STACK.html               # HTML rendering of STACK.md
  CATALOG.md               # every kept image + the caption that goes above it in the PR
  CATALOG.html             # HTML rendering of CATALOG.md, with inline thumbnails
  report.md                # how the shots were made, findings, limitations
  report.html              # same, with inline thumbnails (optional)
  seed_*.py, capture_*.mjs, serve_rev.sh   # reproducible tooling
  <bookmark>/              # e.g. notifications3/, audit-log2/
    <NN>-<screen>.png      # e.g. 01-topbar-badge.png, 02-drawer-list.png
```

- `<name>` is the stack or effort, e.g. `notifications` or `audit-log`; ask if
  it's unclear. `<bookmark>` drops the `stefan/` prefix.
- Screen names are short, kebab-case, and describe the state, not the PR. Prefix
  them with a two-digit number in review-flow order. Use `--` for a variant:
  `--details` (scrolled to the details section), `--confirm-dialog`, `--1024`
  (narrow viewport).

## STACK.md

One row per revision in stack order, bottom first. Include revisions with no UI,
so the table explains the whole stack.

```markdown
# <name> stack

| Bookmark       | PR   | How it fits                                                                                  | Screenshots        |
| -------------- | ---- | -------------------------------------------------------------------------------------------- | ------------------ |
| notifications1 | #101 | Adds the `Notification` table and persistence layer that later revisions write to.           | —                  |
| notifications2 | #102 | Extracts a shared form builder so the notification settings page can reuse it; no UI change. | —                  |
| notifications3 | #103 | Shows unread notification badges in the top bar and adds the notification drawer.            | 3 (see CATALOG.md) |
```

- "How it fits" is one or two sentences. Say what the revision adds and why the
  revision above needs it, not how it's implemented. Write it from the
  revision's diff and description.
- Get PR numbers from the bookmark's GitHub PR if known; otherwise leave "—".
- Regenerate the table and `STACK.html` when the stack changes (inserted `N.5`,
  dropped or merged revisions), and mark merged revisions "merged".

## CATALOG.md

The single source of caption text. Each Description is copied verbatim as the
line above that image in the PR test plan, so write it for a reviewer who has
only the PR in front of them.

```markdown
# <name> screenshots

| Revision       | Image                               | Description                                  |
| -------------- | ----------------------------------- | -------------------------------------------- |
| notifications3 | notifications3/01-topbar-badge.png  | Unread notification count appears in top bar |
| notifications3 | notifications3/02-drawer-list.png   | Notification drawer lists recent items       |
| notifications3 | notifications3/03-mark-all-read.png | Marking all as read clears the unread badge  |
```

- One row per kept image. Rows go in stack order, and within a revision in
  review-flow order: starting state, then actions, then outcomes.
- Image paths are relative to `scratch/<name>/`.
- Write the description while inspecting (step 5): open the image next to the
  revision's diff and say what feature the image shows.
- Update `CATALOG.md` and `CATALOG.html` whenever images are added, deleted or
  recaptured.
- When a fix changes a captured screen, recapture the affected images and
  update `CATALOG.md`, `CATALOG.html`, `report.md` and any PR description drafts
  that mention the bug. Tell Stefan exactly which images to re-upload to which
  PRs.

### Writing descriptions

- One line, plain English, about 5–15 words. Say what the reviewer is looking
  at in product terms: "Can invite a new member", "Rejected review shows the
  reviewer's reason".
- Describe the feature, not the process. Never mention QA setup or provenance:
  no "stack-tip QA", "throwaway database", "fake users", "seeded", "not rerun",
  "revision QA", "does not verify migration", commit hashes, environment names,
  or report section numbers. Those go in report.md, if anywhere.
- No hedging or test-coverage claims. A screenshot shows a screen; it doesn't
  "verify" anything.
- If the image shows a bug, say so plainly: "Pending review incorrectly shows an
  approved badge". Never caption a broken screen as working.
- For before/after pairs, start with "Before:" / "After:".
- Bad: "Supplied stack-tip QA in throwaway qa_db with fake users shows the
  notification badge; not rerun here and does not verify migration execution."
  Good: "Unread notification count appears in top bar".

## HTML renderings

Generate `STACK.html` from `STACK.md` and `CATALOG.html` from `CATALOG.md` as
self-contained HTML files in `scratch/<name>/`.

- Render the markdown with Python-Markdown via
  `uv run --no-project --with markdown` (using the `tables` extension) and inline
  CSS, with no external stylesheets or scripts.
- Keep `STACK.md` and `CATALOG.md` as the source of truth, and regenerate the
  HTML files whenever the markdown changes.
- In `STACK.html`, link each revision's screenshot count to its section or rows
  in `CATALOG.html` (for example `CATALOG.html#<bookmark>`).
- In `CATALOG.html`, add anchors per revision (`id="<bookmark>"`) and render
  each image path as an inline thumbnail (`<img src="<relative-path>">`) wrapped
  in a link to the full-size PNG, alongside the verbatim description.
- Check that both HTML files open cleanly, with valid tables and working
  relative image paths.

## Process

### 1. Scope

- List the stack's revisions:
  `jj log -r '<first>::<last>' -T 'bookmarks ++ " " ++ description.first_line() ++ "\n"'`.
- For each, read its diff (`jj diff --stat -r <bm>`) to
  decide whether it changes UI, and which screens and states show the change.
- Write the plan down before capturing: per bookmark, the screens and states.

### 2. Seed realistic data

- Write a seed script under `scratch/<name>/` and run it against the local
  database. It must be idempotent: delete its own previous rows first, matched
  by a `[QA]` title prefix or a fixed id. A reused row must have every field the
  scenario depends on reset, not only the ones the script usually sets.
- Use a dedicated QA user. Create it if missing, and don't reset its password on
  every run, or the browser logs out.
- Make data realistic: plausible titles and bodies, real relations, several
  authors, system rows, timestamps spread over hours.
- Make it coherent too: every screen should tell one believable story. A reply
  answers the question that was asked, numbers in a summary match the data
  behind them, and a file's name matches its contents. A scripted or fake
  responder that falls back to a default answer will put unrelated text on
  screen, so give each prompt you capture its own scripted response.
- Generate test files (uploads, imports, fixtures) with a script kept next to
  the seed script, so a rerun produces the same data. Never rely on leftovers
  in `/tmp`. Make the contents plausible for what the file claims to be (varied
  rows and realistic values, not millions of copies of one line).
- When a scenario needs external state or a specific setup step, make it
  explicit in the script's arguments (`SCENARIO=…`, `SETUP=1`).

### 3. Serve one revision at a time

Never capture a lower PR from the tip. Use a throwaway server per revision
(`scratch/<name>/serve_rev.sh <bookmark>`):

- Switch to the bookmark in the current workspace (`jj new <bookmark>` or
  `jj edit <bookmark>`); do not create extra `jj` workspaces. Record the
  starting revision so you can restore it at the end.
- Re-sync `.venv` (`uv sync --frozen`) or `node_modules` only when a revision's
  lockfile differs from the current environment. Never symlink build outputs or
  `node_modules` into the working tree: symlinks can be snapshotted into a
  commit.
- Build the frontend assets if the revision changes them, start the app server
  on a dedicated local port, and wait for its health check endpoint to return 200.
- `--stop` kills the server. Always stop it at the end.
- In a Lima VM where memory is tight, a build takes much longer with the dev
  stack running: check if user systemd dev services are running
  (`systemctl --user list-units --type=service --state=running`), stop them
  first, tell Stefan, and start them again when done. On macOS, only stop a
  local dev server if memory or ports conflict.
- Loop over the bookmarks in a background script (`run_all.sh`): serve, capture,
  stop, with one log line per revision. Read the log when it finishes.

### 4. Capture

- Use Playwright to capture screenshots. In a Linux arm64 VM, set
  `PLAYWRIGHT_HOST_PLATFORM_OVERRIDE=ubuntu24.04-arm64` (omit it on macOS).
- Viewport 1440×900. Never full-page. Scroll the relevant element into view
  (`scrollIntoView({block: "start"})` for sections, `center` for buttons and
  target rows) and wait about 500 ms before each shot.
- Before each shot, wait for the content the shot is meant to show (the reply
  text, the new row, the dialog's title), not for a transient indicator such as
  a spinner or a "working" label. A fast backend can show and clear the
  indicator before the script looks, which leaves the capture waiting until it
  times out. Fixed sleeps are only for letting the layout settle once the
  content is there.
- Capture every state the PR adds: empty, loading, success, error, disabled,
  dialogs (open, filled, acknowledged), blocked or stacked variants, and the
  list view if it changes.
- Capture the same set of screens at every revision of a feature series, so
  adjacent PRs compare like for like.
- Record failed API or network responses (status ≥ 400) and print them. Any
  error means the shot is wrong; find out why first.

### 5. Inspect every image and write the catalog

- Open every PNG alongside the revision's diff. Check that it shows what that
  revision adds and nothing from later revisions (e.g. revision 3 must not show
  a label added in revision 4).
- For each status or variant, check the screen shows that state and nothing
  left over from another one, e.g. no verdict badge on a pending review.
- Delete duplicates and useless shots (a scroll that changed nothing, a list
  with the column off-screen).
- After every capture run, trim the folder to the catalog: delete any image the
  scripts wrote that has no CATALOG.md row (shared scripts often save states
  that only some revisions need) and any debug shots. Diff the folder's image
  list against the catalog's paths, so nothing is missing and nothing extra is
  left to be uploaded by mistake.
- Add a CATALOG.md row for each kept image, following "Writing descriptions".
- Note real bugs the screenshots reveal: missing punctuation, wrapping buttons,
  overflowing inputs, misplaced indicators, broken pages. Point to the file and
  line. Don't fix them unless asked.
- If something can't be captured (an unreachable external service, data shown by
  design on another page), say why in report.md and show the closest true state.

### Recapturing after a change

When the stack changes after a QA run (review fixes, a refactor, a dependency
swap), compare the new captures with the previous ones instead of only looking
at the new set. Regressions hide in screens that "look fine" on their own.

- Before recapturing, copy the current images to a backup outside
  `scratch/<name>/`. Capture scripts usually clear a revision's folder first, so
  a failed run would otherwise delete the last good shots.
- Recapture, then build a side-by-side image (before | after) for every image
  that exists in both sets, and look at every pair, cropped to the part that
  matters if the screens are large. A pixel diff tells you which images
  changed, not whether the change is right: timestamps alone make every image
  differ.
- Sort every difference into one of three kinds:
  - intended (what the change was for);
  - a regression the change caused, which you fix in the revision that
    introduced it, then recapture and compare again;
  - unrelated (data, environment or main's changes), which you note in
    report.md with the reason.
- If a screen differs because the test environment changed rather than the
  code, confirm that the code involved is the same before you call it
  unrelated.
- When a refactor is meant to keep the UI unchanged, check the states the old
  code handled for free (scrolling, wrapping, empty and long content) and
  capture one that exercises them if the current shots don't.
- Record the outcome in report.md: what changed, which regressions were found
  and fixed, and which differences are expected. Tell Stefan which images to
  re-upload to which PRs.

### 6. Report

`report.md` is for Stefan, not the PR. It opens with one paragraph on how the
shots were made (revisions served, seed data, anything reused or not rerun),
then a section per bookmark with findings only:

```markdown
## notifications3: unread badge and notification drawer

Images: 3 (see CATALOG.md)

Found:

- "Mark all as read" wraps onto two lines next to the filter input
  (`frontend/src/components/NotificationDrawer.tsx:42`).
```

- Provenance, staleness and limitations belong here, never in CATALOG.md.
- Generate `STACK.html` and `CATALOG.html` (and optionally `report.html` with
  thumbnails and the catalog descriptions), and check that they render.

### 7. PR test plan

When Stefan asks for a test plan, or pastes his PR's uploaded images, return
paste-ready markdown for the PR's test plan section, and nothing else in it:

```
- includes tests 🧪

Unread notification count appears in top bar
<img width="1440" height="900" alt="01-topbar-badge" src="https://github.com/user-attachments/assets/..." />

Notification drawer lists recent items
<img width="1440" height="900" alt="02-drawer-list" src="https://github.com/user-attachments/assets/..." />
```

- `- includes tests 🧪` only when the PR's diff adds or modifies test files
  (check `jj diff --stat`); factories, fixtures and Storybook stories don't
  count. Never describe the tests or list test commands.
- Then, per image in CATALOG.md order, its Description verbatim on one line,
  then the image. At most one line above each image.
- Map pasted URLs to catalog rows by alt text or filename. Keep his URLs and alt
  text exactly. If a pasted image has no catalog row, or doesn't match its
  row's description, look at it, fix CATALOG.md, then use the fixed line.
- No headings, notes, provenance or summaries in the section.

### 8. Clean up

- Stop the revision server, return the workspace to its starting revision, and
  abandon any stray empty commits created while switching revisions.
- Remove any temporary capture files created outside `scratch/<name>/`.
- If you stopped any user systemd dev services or local dev servers, restart
  them and confirm they answer.
- Leave the seed, capture and serve scripts in `scratch/<name>/` so the run can
  be repeated.
- Tell Stefan what was captured, where (CATALOG.md), what's broken, and any
  local database changes needed (e.g. re-applying an edited migration).
