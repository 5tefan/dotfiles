//! End-to-end integration tests for the `jj` review-stack workflow.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result};
use serde_json::json;
use tempfile::TempDir;

const REPO: &str = "owner/project";
const BIN: &str = env!("CARGO_BIN_EXE_zed-pr-review");

fn real_git() -> PathBuf {
    for path in [
        "/usr/bin/git",
        "/opt/homebrew/bin/git",
        "/usr/local/bin/git",
    ] {
        if Path::new(path).exists() {
            return PathBuf::from(path);
        }
    }
    PathBuf::from("git")
}

fn write_executable(path: &Path, content: &str) -> Result<()> {
    fs::write(path, content)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

struct StackFixture {
    _temp: TempDir,
    root: PathBuf,
    server: PathBuf,
    control: PathBuf,
    bin_dir: PathBuf,
    gh_calls: PathBuf,
    gh_payloads: PathBuf,
    editor: PathBuf,
    previous_commit: String,
}

impl StackFixture {
    fn new() -> Result<Self> {
        let temp = TempDir::new()?;
        let root = temp.path().join("repo");
        let server = temp.path().join("server.git");
        let bin_dir = temp.path().join("bin");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&bin_dir)?;

        let git_bin = real_git();
        run_ok(Command::new(&git_bin).args(["init", "--bare"]).arg(&server))?;
        run_ok(
            Command::new("jj")
                .current_dir(&root)
                .args(["git", "init", "--colocate"]),
        )?;
        run_ok(Command::new("jj").current_dir(&root).args([
            "config",
            "set",
            "--repo",
            "user.name",
            "Stefan",
        ]))?;
        run_ok(Command::new("jj").current_dir(&root).args([
            "config",
            "set",
            "--repo",
            "user.email",
            "stefan@example.com",
        ]))?;
        run_ok(Command::new("jj").current_dir(&root).args([
            "config",
            "set",
            "--repo",
            "aliases.sb",
            r#"["edit", "@-"]"#,
        ]))?;
        run_ok(Command::new("jj").current_dir(&root).args([
            "config",
            "set",
            "--repo",
            "aliases.sf",
            r#"["edit", "@+"]"#,
        ]))?;
        run_ok(Command::new("jj").current_dir(&root).args([
            "config",
            "set",
            "--repo",
            "aliases.l",
            r#"["log", "-r", "main | immutable_heads()-..@ | @::"]"#,
        ]))?;

        // Base commit on main.
        fs::write(root.join("base.txt"), "base line\n")?;
        run_ok(
            Command::new("jj")
                .current_dir(&root)
                .args(["commit", "-m", "base"]),
        )?;
        run_ok(
            Command::new("jj")
                .current_dir(&root)
                .args(["bookmark", "create", "main", "-r", "@-"]),
        )?;
        let main_sha = jj_output(
            &root,
            &["log", "-r", "main", "--no-graph", "-T", "commit_id"],
        )?;

        // PR #101: two commits (squashed into 1 review revision by `open`).
        fs::write(root.join("one.txt"), "alpha\nbeta\n")?;
        run_ok(
            Command::new("jj")
                .current_dir(&root)
                .args(["commit", "-m", "pr 101 commit 1"]),
        )?;
        fs::write(root.join("two.txt"), "gamma\n")?;
        run_ok(
            Command::new("jj")
                .current_dir(&root)
                .args(["commit", "-m", "pr 101 commit 2"]),
        )?;
        let pr1_head = jj_output(&root, &["log", "-r", "@-", "--no-graph", "-T", "commit_id"])?;

        // PR #102: stacked on PR #101.
        fs::write(root.join("three.txt"), "delta\nepsilon\n")?;
        run_ok(
            Command::new("jj")
                .current_dir(&root)
                .args(["commit", "-m", "pr 102 commit"]),
        )?;
        let pr2_head = jj_output(&root, &["log", "-r", "@-", "--no-graph", "-T", "commit_id"])?;

        // Push refs to local bare server.
        run_ok(Command::new(&git_bin).current_dir(&root).args([
            "remote",
            "add",
            "origin",
            "https://github.com/owner/project.git",
        ]))?;
        for spec in [
            format!("{main_sha}:refs/heads/main"),
            format!("{pr1_head}:refs/pull/101/head"),
            format!("{pr1_head}:refs/heads/feat/pr-101"),
            format!("{pr2_head}:refs/pull/102/head"),
            format!("{pr2_head}:refs/heads/feat/pr-102"),
        ] {
            run_ok(Command::new(&git_bin).current_dir(&root).args([
                "push",
                server.to_str().unwrap(),
                &spec,
            ]))?;
        }

        // Return @ to user's own WIP on main.
        run_ok(
            Command::new("jj")
                .current_dir(&root)
                .args(["new", "main", "-m", "my wip"]),
        )?;
        let previous_commit =
            jj_output(&root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"])?;

        // Fake `git` wrapper that redirects https://github.com/owner/project.git -> local bare server on fetch.
        let git_wrapper = format!(
            r#"#!/usr/bin/env python3
import os, sys
real_git = {real_git:?}
server = {server:?}
args = sys.argv[1:]
if "fetch" in args:
    os.environ["GIT_ALLOW_PROTOCOL"] = "file:https"
    idx = args.index("fetch")
    args = args[:idx] + ["-c", "protocol.file.allow=always"] + args[idx:]
    args = [server if a == "https://github.com/owner/project.git" else a for a in args]
os.execv(real_git, [real_git] + args)
"#,
            real_git = git_bin.to_str().unwrap(),
            server = server.to_str().unwrap(),
        );
        write_executable(&bin_dir.join("git"), &git_wrapper)?;

        // Fake `gh` serving PR #101 and PR #102 and recording reviews.
        let pr1_json = json!({
            "number": 101,
            "state": "open",
            "merged": false,
            "merged_at": null,
            "draft": false,
            "html_url": "https://github.com/owner/project/pull/101",
            "title": "First PR",
            "user": { "login": "alice" },
            "head": { "sha": pr1_head, "ref": "feat/pr-101", "repo": { "full_name": REPO } },
            "base": { "sha": main_sha, "ref": "main", "repo": { "full_name": REPO } }
        });
        let pr2_json = json!({
            "number": 102,
            "state": "open",
            "merged": false,
            "merged_at": null,
            "draft": false,
            "html_url": "https://github.com/owner/project/pull/102",
            "title": "Second PR",
            "user": { "login": "alice" },
            "head": { "sha": pr2_head, "ref": "feat/pr-102", "repo": { "full_name": REPO } },
            "base": { "sha": pr1_head, "ref": "feat/pr-101", "repo": { "full_name": REPO } }
        });

        let control = temp.path().join("gh-control.json");
        let gh_calls = temp.path().join("gh-calls.jsonl");
        let gh_payloads = temp.path().join("gh-payloads.jsonl");
        fs::write(&gh_payloads, "")?;
        fs::write(
            &control,
            serde_json::to_vec_pretty(&json!({
                "pulls": [pr1_json, pr2_json],
                "pulls_by_number": { "101": pr1_json, "102": pr2_json },
                "files_by_number": {
                    "101": [
                        { "filename": "one.txt", "status": "added", "patch": "@@ -0,0 +1,2 @@\n+alpha\n+beta" },
                        { "filename": "two.txt", "status": "added", "patch": "@@ -0,0 +1 @@\n+gamma" }
                    ],
                    "102": [
                        { "filename": "three.txt", "status": "added", "patch": "@@ -0,0 +1,2 @@\n+delta\n+epsilon" }
                    ]
                }
            }))?,
        )?;

        let gh_script = format!(
            r#"#!/usr/bin/env python3
import json, sys
control_path = {control:?}
calls_path = {calls:?}
payloads_path = {payloads:?}
args = sys.argv[1:]
with open(calls_path, "a") as f:
    f.write(json.dumps(args) + "\n")
with open(control_path) as f:
    ctrl = json.load(f)

if args[:2] == ["repo", "view"]:
    print(json.dumps({{"nameWithOwner": "owner/project", "url": "https://github.com/owner/project"}}))
    sys.exit(0)

if args and args[0] == "api":
    method = "GET"
    endpoint = None
    slurp = "--slurp" in args
    i = 1
    while i < len(args):
        if args[i] in ("--hostname", "--header", "--input"):
            i += 2
        elif args[i] == "--method":
            method = args[i+1]
            i += 2
        elif args[i].startswith("-"):
            i += 1
        else:
            endpoint = args[i]
            i += 1
    if endpoint == "user":
        print(json.dumps({{"login": "stefan"}}))
        sys.exit(0)
    if endpoint == "repos/owner/project/pulls?state=open&sort=created&direction=asc&per_page=100":
        out = [ctrl["pulls"]] if slurp else ctrl["pulls"]
        print(json.dumps(out))
        sys.exit(0)
    for num in ("101", "102"):
        if endpoint == f"repos/owner/project/pulls/{{num}}":
            print(json.dumps(ctrl["pulls_by_number"][num]))
            sys.exit(0)
        if endpoint == f"repos/owner/project/pulls/{{num}}/files?per_page=100":
            files = ctrl["files_by_number"][num]
            print(json.dumps([files] if slurp else files))
            sys.exit(0)
        if endpoint == f"repos/owner/project/pulls/{{num}}/reviews?per_page=100":
            print(json.dumps([[]] if slurp else []))
            sys.exit(0)
        if endpoint == f"repos/owner/project/pulls/{{num}}/reviews" and method == "POST":
            payload = json.loads(sys.stdin.read())
            with open(payloads_path, "a") as f:
                f.write(json.dumps({{"pr": int(num), "payload": payload}}) + "\n")
            state_map = {{"APPROVE": "APPROVED", "COMMENT": "COMMENTED", "REQUEST_CHANGES": "CHANGES_REQUESTED"}}
            print(json.dumps({{
                "id": 777,
                "html_url": f"https://github.com/owner/project/pull/{{num}}#pullrequestreview-777",
                "state": state_map[payload["event"]],
                "commit_id": payload["commit_id"],
                "body": payload["body"],
                "user": {{"login": "stefan"}}
            }}))
            sys.exit(0)

sys.stderr.write(f"Unhandled gh call: {{args}}\n")
sys.exit(1)
"#,
            control = control.to_str().unwrap(),
            calls = gh_calls.to_str().unwrap(),
            payloads = gh_payloads.to_str().unwrap(),
        );
        write_executable(&bin_dir.join("gh"), &gh_script)?;

        let editor = bin_dir.join("fake-editor");
        write_executable(
            &editor,
            r#"#!/bin/sh
if [ -n "${TEST_EDITOR_CAPTURE+x}" ]; then
    cp "$1" "$TEST_EDITOR_CAPTURE"
fi
if [ -n "${TEST_EDITOR_BODY+x}" ]; then
    tmp="$1.tmp"
    printf '%s\n' "$TEST_EDITOR_BODY" > "$tmp"
    cat "$1" >> "$tmp"
    mv "$tmp" "$1"
else
    printf 'LGTM from test\n' > "$1"
fi
"#,
        )?;

        Ok(Self {
            _temp: temp,
            root,
            server,
            control,
            bin_dir,
            gh_calls,
            gh_payloads,
            editor,
            previous_commit,
        })
    }

    fn path_env(&self) -> String {
        let base = std::env::var("PATH").unwrap_or_default();
        format!("{}:{base}", self.bin_dir.display())
    }

    fn run_cli(&self, args: &[&str], stdin_data: &str, envs: &[(&str, &str)]) -> Result<Output> {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&self.root)
            .env("PATH", self.path_env())
            .env("ZED_WORKTREE_ROOT", &self.root)
            .env_remove("ZED_FILE")
            .env_remove("ZED_ROW")
            .env_remove("ZED_COLUMN")
            .env_remove("ZED_SELECTED_TEXT")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().context("spawn zed-pr-review")?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_data.as_bytes())?;
        }
        child.wait_with_output().context("wait zed-pr-review")
    }

    fn gh_call_count(&self) -> usize {
        fs::read_to_string(&self.gh_calls)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
}

fn run_ok(cmd: &mut Command) -> Result<()> {
    let out = cmd.output()?;
    anyhow::ensure!(
        out.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn jj_output(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("jj")
        .current_dir(root)
        .env("JJ_PAGER", "cat")
        .args(["--no-pager", "--color=never"])
        .args(args)
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "jj failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

#[test]
fn full_stack_open_navigate_comment_submit_badges_and_close() -> Result<()> {
    let fx = StackFixture::new()?;

    // 1. Open PR #101 — builds both review/pr-101 and review/pr-102, checks out review/pr-101.
    let open = fx.run_cli(&["--pr", "101", "open"], "", &[])?;
    assert!(
        open.status.success(),
        "open failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&open.stdout),
        String::from_utf8_lossy(&open.stderr)
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("one.txt"))?,
        "alpha\nbeta\n"
    );
    assert_eq!(fs::read_to_string(fx.root.join("two.txt"))?, "gamma\n");
    assert!(!fx.root.join("three.txt").exists());

    // 2. Comment locally on PR #101 via editor (must make zero gh calls).
    let calls_before = fx.gh_call_count();
    let one_path = fx.root.join("one.txt");
    let captured_template = fx._temp.path().join("comment-template.md");
    let c1 = fx.run_cli(
        &["--editor", fx.editor.to_str().unwrap(), "comment"],
        "",
        &[
            ("ZED_FILE", one_path.to_str().unwrap()),
            ("ZED_ROW", "1"),
            ("ZED_COLUMN", "1"),
            ("ZED_SELECTED_TEXT", "alpha"),
            ("TEST_EDITOR_BODY", "nit on alpha"),
            ("TEST_EDITOR_CAPTURE", captured_template.to_str().unwrap()),
        ],
    )?;
    assert!(
        c1.status.success(),
        "comment 1 failed: {}",
        String::from_utf8_lossy(&c1.stderr)
    );
    assert_eq!(fx.gh_call_count(), calls_before, "comment must be offline");
    let template_text = fs::read_to_string(&captured_template)?;
    assert!(
        template_text.contains("#| one.txt:1–1 RIGHT\n"),
        "expected selected location in comment template:\n{template_text}"
    );
    assert!(
        template_text.contains("#| > 1 | alpha\n"),
        "expected selected line in comment template:\n{template_text}"
    );

    // Leaving the editor buffer blank (only #| reference lines) cancels without saving.
    let blank = fx.run_cli(
        &["--editor", fx.editor.to_str().unwrap(), "comment"],
        "",
        &[
            ("ZED_FILE", one_path.to_str().unwrap()),
            ("ZED_ROW", "1"),
            ("ZED_COLUMN", "1"),
            ("ZED_SELECTED_TEXT", "alpha"),
            ("TEST_EDITOR_BODY", ""),
        ],
    )?;
    assert!(
        blank.status.success(),
        "blank comment failed: {}",
        String::from_utf8_lossy(&blank.stderr)
    );
    assert!(
        String::from_utf8_lossy(&blank.stdout).contains("Blank comment: cancelled."),
        "expected blank cancellation message, got: {}",
        String::from_utf8_lossy(&blank.stdout)
    );

    // 3. Move up the stack with `sf`, comment locally on PR #102.
    let sf = fx.run_cli(&["sf"], "", &[])?;
    assert!(
        sf.status.success(),
        "sf failed: {}",
        String::from_utf8_lossy(&sf.stderr)
    );
    assert_eq!(
        fs::read_to_string(fx.root.join("three.txt"))?,
        "delta\nepsilon\n"
    );
    let three_path = fx.root.join("three.txt");
    let c2 = fx.run_cli(
        &["--editor", fx.editor.to_str().unwrap(), "comment"],
        "",
        &[
            ("ZED_FILE", three_path.to_str().unwrap()),
            ("ZED_ROW", "1"),
            ("ZED_COLUMN", "1"),
            ("ZED_SELECTED_TEXT", "delta"),
            ("TEST_EDITOR_BODY", "comment on delta"),
        ],
    )?;
    assert!(
        c2.status.success(),
        "comment 2 failed: {}",
        String::from_utf8_lossy(&c2.stderr)
    );

    // 4. Move back down with `sb`, add a second comment on PR #101.
    let sb = fx.run_cli(&["sb"], "", &[])?;
    assert!(sb.status.success());
    let two_path = fx.root.join("two.txt");
    let c3 = fx.run_cli(
        &["--editor", fx.editor.to_str().unwrap(), "comment"],
        "",
        &[
            ("ZED_FILE", two_path.to_str().unwrap()),
            ("ZED_ROW", "1"),
            ("ZED_COLUMN", "1"),
            ("ZED_SELECTED_TEXT", "gamma"),
            ("TEST_EDITOR_BODY", "second comment on pr101"),
        ],
    )?;
    assert!(c3.status.success());

    // 5. Verify `log_data::load` attaches live pending comment badges.
    let snap = zed_pr_review::log_data::load(&fx.root)?;
    let rendered: String = snap
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("[2 pending]"),
        "expected [2 pending] in:\n{rendered}"
    );
    assert!(
        rendered.contains("[1 pending]"),
        "expected [1 pending] in:\n{rendered}"
    );

    // 6. Approve PR #101 via `finish` (choice 3 -> 1 for Approve with comment), verify it stays on the stack!
    let finish1 = fx.run_cli(
        &["--editor", fx.editor.to_str().unwrap(), "finish"],
        "3\n1\n",
        &[],
    )?;
    assert!(
        finish1.status.success(),
        "finish 101 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&finish1.stdout),
        String::from_utf8_lossy(&finish1.stderr)
    );
    let snap_after = zed_pr_review::log_data::load(&fx.root)?;
    let rendered_after: String = snap_after
        .lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered_after.contains("[✓ approved]"),
        "expected [✓ approved] in:\n{rendered_after}"
    );

    // 7. Move up to PR #102, abandon its draft via choice 1 (stays on stack), then close stack via choice 5.
    assert!(fx.run_cli(&["sf"], "", &[])?.status.success());
    let abandon = fx.run_cli(&["finish"], "1\n", &[])?;
    assert!(
        abandon.status.success(),
        "abandon draft failed: {}",
        String::from_utf8_lossy(&abandon.stderr)
    );
    let close = fx.run_cli(&["finish"], "5\n", &[])?;
    assert!(
        close.status.success(),
        "close via finish 5 failed: {}",
        String::from_utf8_lossy(&close.stderr)
    );
    let now = jj_output(
        &fx.root,
        &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
    )?;
    assert_eq!(now, fx.previous_commit);

    // Confirm commenting outside a review revision is rejected.
    let rejected = fx.run_cli(
        &["comment"],
        "nope\n",
        &[
            ("ZED_FILE", fx.root.join("base.txt").to_str().unwrap()),
            ("ZED_ROW", "1"),
            ("ZED_COLUMN", "1"),
            ("ZED_SELECTED_TEXT", "base"),
        ],
    )?;
    assert!(!rejected.status.success());

    Ok(())
}

#[test]
fn agent_cli_review_inspection_flag_commenting_and_github_quoting() -> Result<()> {
    let fx = StackFixture::new()?;

    // Open PR #101 (checked out at review/pr-101; PR #102 is also in the stack).
    let open = fx.run_cli(&["--pr", "101", "open"], "", &[])?;
    assert!(
        open.status.success(),
        "open failed: {}",
        String::from_utf8_lossy(&open.stderr)
    );
    let at_before = jj_output(
        &fx.root,
        &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
    )?;

    // Reset gh call log to verify offline read/draft commands do not call gh.
    fs::write(&fx.gh_calls, "")?;

    // 1. `review-info --json` lists bottom-to-top PRs offline.
    let info = fx.run_cli(&["review-info", "--json"], "", &[])?;
    assert!(
        info.status.success(),
        "review-info failed: {}",
        String::from_utf8_lossy(&info.stderr)
    );
    let info_json: serde_json::Value = serde_json::from_slice(&info.stdout)?;
    let prs = info_json.as_array().unwrap();
    assert_eq!(prs.len(), 2);
    assert_eq!(prs[0]["number"], 101);
    assert_eq!(prs[0]["is_current"], true);
    assert_eq!(prs[0]["draft_comment_count"], 0);
    assert_eq!(prs[1]["number"], 102);
    assert_eq!(prs[1]["is_current"], false);

    // 2. `diff --pr 102 --file three.txt` prints cached patch offline.
    let diff = fx.run_cli(&["diff", "--pr", "102", "--file", "three.txt"], "", &[])?;
    assert!(
        diff.status.success(),
        "diff failed: {}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let diff_out = String::from_utf8(diff.stdout)?;
    assert!(diff_out.contains("diff --git a/three.txt b/three.txt"));
    assert!(diff_out.contains("+delta"));

    // 3. Flag-based agent comment on PR #102 while @ stays on PR #101!
    let c102 = fx.run_cli(
        &[
            "comment",
            "--agent",
            "--pr",
            "102",
            "--path",
            "three.txt",
            "--line",
            "1",
            "--body",
            "Check edge case.\n\n```rust\nlet x = 1;\n```",
        ],
        "",
        &[],
    )?;
    assert!(
        c102.status.success(),
        "comment 102 failed: {}",
        String::from_utf8_lossy(&c102.stderr)
    );
    let c102_out = String::from_utf8(c102.stdout)?;
    assert!(c102_out.contains("PR #102"));
    assert!(c102_out.contains("three.txt:1"));
    assert!(c102_out.contains("[agent]"));

    // Verify @ did not move.
    let at_after = jj_output(
        &fx.root,
        &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
    )?;
    assert_eq!(at_before, at_after);

    // 4. Duplicate comment is rejected cleanly.
    let dup = fx.run_cli(
        &[
            "comment",
            "--agent",
            "--pr",
            "102",
            "--path",
            "three.txt",
            "--line",
            "1",
            "--body",
            "Check edge case.\n\n```rust\nlet x = 1;\n```",
        ],
        "",
        &[],
    )?;
    assert!(!dup.status.success());
    assert!(String::from_utf8_lossy(&dup.stderr).contains("Duplicate comment"));

    // 5. Invalid path and out-of-bounds line are rejected cleanly.
    let bad_path = fx.run_cli(
        &[
            "comment",
            "--agent",
            "--pr",
            "102",
            "--path",
            "missing.txt",
            "--line",
            "1",
            "--body",
            "nope",
        ],
        "",
        &[],
    )?;
    assert!(!bad_path.status.success());

    let bad_line = fx.run_cli(
        &[
            "comment",
            "--agent",
            "--pr",
            "102",
            "--path",
            "three.txt",
            "--line",
            "99",
            "--body",
            "nope",
        ],
        "",
        &[],
    )?;
    assert!(!bad_line.status.success());

    // 6. `--body-file` and `--body -` work on current PR #101.
    let body_file = fx._temp.path().join("comment_body.md");
    fs::write(&body_file, "First para.\n\nSecond para.\n")?;
    let c101_a = fx.run_cli(
        &[
            "comment",
            "--agent",
            "--path",
            "one.txt",
            "--start-line",
            "1",
            "--line",
            "2",
            "--body-file",
            body_file.to_str().unwrap(),
        ],
        "",
        &[],
    )?;
    assert!(
        c101_a.status.success(),
        "comment 101 body-file failed: {}",
        String::from_utf8_lossy(&c101_a.stderr)
    );

    let c101_b = fx.run_cli(
        &["comment", "--path", "two.txt", "--line", "1", "--body", "-"],
        "Human comment via stdin\n",
        &[],
    )?;
    assert!(
        c101_b.status.success(),
        "comment 101 stdin failed: {}",
        String::from_utf8_lossy(&c101_b.stderr)
    );

    // 7. `list --pr 102 --json` returns raw unquoted body + `agent: true` offline.
    let list102 = fx.run_cli(&["list", "--pr", "102", "--json"], "", &[])?;
    assert!(
        list102.status.success(),
        "list 102 failed: {}",
        String::from_utf8_lossy(&list102.stderr)
    );
    let list102_json: serde_json::Value = serde_json::from_slice(&list102.stdout)?;
    assert_eq!(list102_json["pr"]["number"], 102);
    let comments102 = list102_json["comments"].as_array().unwrap();
    assert_eq!(comments102.len(), 1);
    assert_eq!(comments102[0]["agent"], true);
    assert_eq!(
        comments102[0]["body"],
        "Check edge case.\n\n```rust\nlet x = 1;\n```"
    );

    // None of the inspection/comment/list commands should have called `gh`.
    assert!(
        fs::read_to_string(&fx.gh_calls)?.trim().is_empty(),
        "offline commands unexpectedly called gh"
    );

    // 8. Submitting PR #101 renders agent comment as blockquote + `\- an agent` on GitHub
    //    while keeping human comment unquoted.
    let submit = fx.run_cli(
        &["--editor", fx.editor.to_str().unwrap(), "submit-comment"],
        "",
        &[],
    )?;
    assert!(
        submit.status.success(),
        "submit-comment failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&submit.stdout),
        String::from_utf8_lossy(&submit.stderr)
    );
    let posted_raw = fs::read_to_string(&fx.gh_payloads)?;
    let posted: serde_json::Value = serde_json::from_str(posted_raw.lines().last().unwrap())?;
    assert_eq!(posted["pr"], 101);
    let posted_comments = posted["payload"]["comments"].as_array().unwrap();
    assert_eq!(posted_comments.len(), 2);
    assert_eq!(
        posted_comments[0]["body"],
        "> First para.\n>\n> Second para.\n\n\\- an agent"
    );
    assert_eq!(posted_comments[1]["body"], "Human comment via stdin");

    Ok(())
}

#[test]
fn comment_works_when_workspace_root_is_reached_through_a_symlink() -> Result<()> {
    let fx = StackFixture::new()?;
    let open = fx.run_cli(&["--pr", "101", "open"], "", &[])?;
    assert!(
        open.status.success(),
        "open failed: {}",
        String::from_utf8_lossy(&open.stderr)
    );

    let alias_root = fx._temp.path().join("repo-alias");
    std::os::unix::fs::symlink(&fx.root, &alias_root)?;
    let aliased_file = alias_root.join("one.txt");

    let ok = fx.run_cli(
        &["--editor", fx.editor.to_str().unwrap(), "comment"],
        "",
        &[
            ("ZED_WORKTREE_ROOT", alias_root.to_str().unwrap()),
            ("ZED_FILE", aliased_file.to_str().unwrap()),
            ("ZED_ROW", "1"),
            ("ZED_COLUMN", "1"),
            ("ZED_SELECTED_TEXT", "alpha"),
            ("TEST_EDITOR_BODY", "comment via symlinked root"),
        ],
    )?;
    assert!(
        ok.status.success(),
        "comment through symlinked root failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    let rejected = fx.run_cli(
        &["--directory", fx.root.to_str().unwrap(), "comment"],
        "comment via unrelated alias\n",
        &[
            ("ZED_FILE", aliased_file.to_str().unwrap()),
            ("ZED_ROW", "1"),
            ("ZED_COLUMN", "1"),
            ("ZED_SELECTED_TEXT", "alpha"),
        ],
    )?;
    assert!(
        !rejected.status.success(),
        "explicit --directory should still reject an unrelated symlink alias"
    );
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("selected file uses an alias outside the configured repository root")
    );

    Ok(())
}

#[test]
fn edit_and_remove_work_offline_on_active_review_stack() -> Result<()> {
    let fx = StackFixture::new()?;

    // Open PR #101 (squashed 2-commit review revision); PR #102 is stacked above it.
    let open = fx.run_cli(&["--pr", "101", "open"], "", &[])?;
    assert!(
        open.status.success(),
        "open failed: {}",
        String::from_utf8_lossy(&open.stderr)
    );
    let at_before = jj_output(
        &fx.root,
        &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
    )?;

    // Reset gh call log to verify edit/remove stay completely offline.
    fs::write(&fx.gh_calls, "")?;

    // Draft one agent comment on PR #101 and one on PR #102.
    let c101 = fx.run_cli(
        &[
            "comment",
            "--agent",
            "--pr",
            "101",
            "--path",
            "one.txt",
            "--line",
            "1",
            "--body",
            "Initial 101 comment",
        ],
        "",
        &[],
    )?;
    assert!(
        c101.status.success(),
        "{}",
        String::from_utf8_lossy(&c101.stderr)
    );

    let c102 = fx.run_cli(
        &[
            "comment",
            "--agent",
            "--pr",
            "102",
            "--path",
            "three.txt",
            "--line",
            "1",
            "--body",
            "Initial 102 comment",
        ],
        "",
        &[],
    )?;
    assert!(
        c102.status.success(),
        "{}",
        String::from_utf8_lossy(&c102.stderr)
    );

    // Edit PR #102 comment non-interactively via --body while @ stays on PR #101.
    let edit102 = fx.run_cli(
        &[
            "edit",
            "--pr",
            "102",
            "1",
            "--agent",
            "--body",
            "Revised 102 comment",
        ],
        "",
        &[],
    )?;
    assert!(
        edit102.status.success(),
        "edit --pr 102 failed: {}",
        String::from_utf8_lossy(&edit102.stderr)
    );
    let list102 = fx.run_cli(&["list", "--pr", "102", "--json"], "", &[])?;
    let list102_json: serde_json::Value = serde_json::from_slice(&list102.stdout)?;
    assert_eq!(list102_json["comments"][0]["body"], "Revised 102 comment");
    assert_eq!(list102_json["comments"][0]["agent"], true);

    // Edit PR #101 comment via --body-file (preserves agent flag) and then via --body -.
    let body_file = fx._temp.path().join("edited_101.md");
    fs::write(&body_file, "\nEdited via file\n\n")?;
    let edit101_file = fx.run_cli(
        &[
            "edit",
            "--pr",
            "101",
            "1",
            "--body-file",
            body_file.to_str().unwrap(),
        ],
        "",
        &[],
    )?;
    assert!(
        edit101_file.status.success(),
        "edit --pr 101 --body-file failed: {}",
        String::from_utf8_lossy(&edit101_file.stderr)
    );
    let list101 = fx.run_cli(&["list", "--pr", "101", "--json"], "", &[])?;
    let list101_json: serde_json::Value = serde_json::from_slice(&list101.stdout)?;
    assert_eq!(list101_json["comments"][0]["body"], "Edited via file");
    assert_eq!(list101_json["comments"][0]["agent"], true);

    let edit101_stdin = fx.run_cli(&["edit", "1", "--body", "-"], "Edited via stdin\n", &[])?;
    assert!(
        edit101_stdin.status.success(),
        "edit 1 --body - failed: {}",
        String::from_utf8_lossy(&edit101_stdin.stderr)
    );
    let list101 = fx.run_cli(&["list", "--pr", "101", "--json"], "", &[])?;
    let list101_json: serde_json::Value = serde_json::from_slice(&list101.stdout)?;
    assert_eq!(list101_json["comments"][0]["body"], "Edited via stdin");
    assert_eq!(list101_json["comments"][0]["agent"], true);

    // Blank non-interactive body is rejected.
    let blank_edit = fx.run_cli(&["edit", "--pr", "101", "1", "--body", "   \n"], "", &[])?;
    assert!(!blank_edit.status.success());

    // Remove comments on both PR #102 and PR #101 via --pr without failing on squashed commits.
    let rm102 = fx.run_cli(&["remove", "--pr", "102", "1"], "", &[])?;
    assert!(
        rm102.status.success(),
        "remove --pr 102 failed: {}",
        String::from_utf8_lossy(&rm102.stderr)
    );
    let list102 = fx.run_cli(&["list", "--pr", "102", "--json"], "", &[])?;
    let list102_json: serde_json::Value = serde_json::from_slice(&list102.stdout)?;
    assert_eq!(list102_json["comments"].as_array().unwrap().len(), 0);

    let rm101 = fx.run_cli(&["remove", "--pr", "101", "1"], "", &[])?;
    assert!(
        rm101.status.success(),
        "remove --pr 101 failed: {}",
        String::from_utf8_lossy(&rm101.stderr)
    );
    let list101 = fx.run_cli(&["list", "--pr", "101", "--json"], "", &[])?;
    let list101_json: serde_json::Value = serde_json::from_slice(&list101.stdout)?;
    assert_eq!(list101_json["comments"].as_array().unwrap().len(), 0);

    // Verify @ did not move and no GitHub calls were made.
    let at_after = jj_output(
        &fx.root,
        &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
    )?;
    assert_eq!(at_before, at_after);
    assert!(
        fs::read_to_string(&fx.gh_calls)?.trim().is_empty(),
        "offline edit/remove unexpectedly called gh"
    );

    Ok(())
}

#[test]
fn request_changes_then_followup_and_reopen_after_author_push() -> Result<()> {
    let fx = StackFixture::new()?;
    let git_bin = real_git();

    // 1. Open PR #101, add an inline comment, and request changes (choice 4).
    assert!(
        fx.run_cli(&["open", "--pr", "101"], "", &[])?
            .status
            .success()
    );
    let c1 = fx.run_cli(
        &[
            "comment",
            "--path",
            "one.txt",
            "--line",
            "1",
            "--body",
            "please fix alpha",
        ],
        "",
        &[],
    )?;
    assert!(
        c1.status.success(),
        "comment 1 failed: {}",
        String::from_utf8_lossy(&c1.stderr)
    );
    let req = fx.run_cli(&["--editor", "false", "finish"], "4\n2\n", &[])?;
    assert!(
        req.status.success(),
        "request changes failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&req.stdout),
        String::from_utf8_lossy(&req.stderr)
    );

    // Submitted review clears pending comments and shows the receipt in `list` and `jj l`.
    let list_after_req = fx.run_cli(&["list", "--pr", "101", "--json"], "", &[])?;
    assert!(list_after_req.status.success());
    let list_json: serde_json::Value = serde_json::from_slice(&list_after_req.stdout)?;
    assert_eq!(list_json["comments"].as_array().unwrap().len(), 0);
    assert_eq!(list_json["submitted"]["state"], "CHANGES_REQUESTED");

    let render_badges = |root: &Path| -> Result<String> {
        let snap = zed_pr_review::log_data::load(root)?;
        Ok(snap
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n"))
    };
    let badges1 = render_badges(&fx.root)?;
    assert!(
        badges1.contains("[✗ changes requested]"),
        "expected [✗ changes requested] in:\n{badges1}"
    );

    // 2. Aborting a follow-up review with a blank message keeps the prior CHANGES_REQUESTED receipt.
    let aborted = fx.run_cli(
        &["--editor", fx.editor.to_str().unwrap(), "finish"],
        "3\n1\n",
        &[("TEST_EDITOR_BODY", "")],
    )?;
    assert!(aborted.status.success());
    assert!(
        String::from_utf8_lossy(&aborted.stdout).contains("last submitted: CHANGES_REQUESTED"),
        "expected last submitted state in menu output:\n{}",
        String::from_utf8_lossy(&aborted.stdout)
    );
    let badges_after_abort = render_badges(&fx.root)?;
    assert!(
        badges_after_abort.contains("[✗ changes requested]"),
        "blank abort should preserve prior receipt in:\n{badges_after_abort}"
    );

    // 3. Follow-up quick approval on the same revision succeeds cleanly with no summary and 0 inline comments,
    // without invoking the editor.
    let approve_same = fx.run_cli(&["--editor", "false", "finish"], "3\n2\n", &[])?;
    assert!(
        approve_same.status.success(),
        "follow-up approve failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&approve_same.stdout),
        String::from_utf8_lossy(&approve_same.stderr)
    );
    let badges2 = render_badges(&fx.root)?;
    assert!(
        badges2.contains("[✓ approved]"),
        "expected [✓ approved] in:\n{badges2}"
    );

    // 4. Draft an unsubmitted comment on PR #102 so we can verify stale-draft preservation.
    assert!(fx.run_cli(&["sf"], "", &[])?.status.success());
    let c102 = fx.run_cli(
        &[
            "comment",
            "--path",
            "three.txt",
            "--line",
            "1",
            "--body",
            "unsubmitted note on 102",
        ],
        "",
        &[],
    )?;
    assert!(c102.status.success());

    // 5. Simulate the author pushing new commits to PR #101 and PR #102 on the remote.
    let author_work = fx._temp.path().join("author-work");
    run_ok(
        Command::new(&git_bin)
            .args(["clone"])
            .arg(&fx.server)
            .arg(&author_work),
    )?;
    run_ok(Command::new(&git_bin).current_dir(&author_work).args([
        "config",
        "user.name",
        "Alice",
    ]))?;
    run_ok(Command::new(&git_bin).current_dir(&author_work).args([
        "config",
        "user.email",
        "alice@example.com",
    ]))?;
    run_ok(
        Command::new(&git_bin)
            .current_dir(&author_work)
            .args(["checkout", "feat/pr-101"]),
    )?;
    fs::write(author_work.join("one.txt"), "alpha fixed\nbeta\n")?;
    run_ok(Command::new(&git_bin).current_dir(&author_work).args([
        "commit",
        "-am",
        "address review feedback on 101",
    ]))?;
    let new_pr1_head = String::from_utf8(
        Command::new(&git_bin)
            .current_dir(&author_work)
            .args(["rev-parse", "HEAD"])
            .output()?
            .stdout,
    )?
    .trim()
    .to_owned();
    run_ok(Command::new(&git_bin).current_dir(&author_work).args([
        "push",
        "--force",
        "origin",
        "HEAD:refs/heads/feat/pr-101",
        "HEAD:refs/pull/101/head",
    ]))?;

    run_ok(
        Command::new(&git_bin)
            .current_dir(&author_work)
            .args(["checkout", "feat/pr-102"]),
    )?;
    run_ok(Command::new(&git_bin).current_dir(&author_work).args([
        "merge",
        "--no-edit",
        "feat/pr-101",
    ]))?;
    fs::write(author_work.join("three.txt"), "updated delta\nepsilon\n")?;
    run_ok(Command::new(&git_bin).current_dir(&author_work).args([
        "commit",
        "-am",
        "update 102 with a new commit",
    ]))?;
    let new_pr2_head = String::from_utf8(
        Command::new(&git_bin)
            .current_dir(&author_work)
            .args(["rev-parse", "HEAD"])
            .output()?
            .stdout,
    )?
    .trim()
    .to_owned();
    run_ok(Command::new(&git_bin).current_dir(&author_work).args([
        "push",
        "--force",
        "origin",
        "HEAD:refs/heads/feat/pr-102",
        "HEAD:refs/pull/102/head",
    ]))?;

    let mut ctrl: serde_json::Value = serde_json::from_slice(&fs::read(&fx.control)?)?;
    ctrl["pulls"][0]["head"]["sha"] = json!(new_pr1_head);
    ctrl["pulls_by_number"]["101"]["head"]["sha"] = json!(new_pr1_head);
    ctrl["pulls"][1]["head"]["sha"] = json!(new_pr2_head);
    ctrl["pulls"][1]["base"]["sha"] = json!(new_pr1_head);
    ctrl["pulls_by_number"]["102"]["head"]["sha"] = json!(new_pr2_head);
    ctrl["pulls_by_number"]["102"]["base"]["sha"] = json!(new_pr1_head);
    ctrl["files_by_number"]["101"][0]["patch"] = json!("@@ -0,0 +1,2 @@\n+alpha fixed\n+beta");
    ctrl["files_by_number"]["102"][0]["patch"] = json!("@@ -0,0 +1,2 @@\n+updated delta\n+epsilon");
    fs::write(&fx.control, serde_json::to_vec_pretty(&ctrl)?)?;

    // 6. Re-run `open --pr 101` (ctrl-shift-g).
    // PR #101's submitted review should be archived and cleared; PR #102's unsubmitted comment is kept.
    let reopen = fx.run_cli(&["open", "--pr", "101"], "", &[])?;
    assert!(
        reopen.status.success(),
        "reopen 101 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&reopen.stdout),
        String::from_utf8_lossy(&reopen.stderr)
    );
    let reopen_stdout = String::from_utf8_lossy(&reopen.stdout);
    assert!(
        reopen_stdout.contains("PR #101 updated; archived previous APPROVED review."),
        "expected archive notice in:\n{reopen_stdout}"
    );
    assert!(
        reopen_stdout.contains("PR #102 updated on GitHub; 1 unsubmitted local comment"),
        "expected stale warning for PR #102 in:\n{reopen_stdout}"
    );

    let badges3 = render_badges(&fx.root)?;
    assert!(
        !badges3.contains("[✓ approved]"),
        "stale approved badge should not appear on updated PR #101:\n{badges3}"
    );
    assert!(
        badges3.contains("[! 1 stale]"),
        "expected [! 1 stale] badge on updated PR #102:\n{badges3}"
    );

    // 7. Approving the updated PR #101 via `finish` succeeds immediately without needing discard!
    let approve_new = fx.run_cli(
        &["--editor", fx.editor.to_str().unwrap(), "finish"],
        "3\n1\n",
        &[("TEST_EDITOR_BODY", "Thanks for the fix, LGTM")],
    )?;
    assert!(
        approve_new.status.success(),
        "approve updated 101 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&approve_new.stdout),
        String::from_utf8_lossy(&approve_new.stderr)
    );

    // Verify all 3 review payloads posted to GitHub had the right events and comment counts.
    let payloads_raw = fs::read_to_string(&fx.gh_payloads)?;
    let payloads: Vec<serde_json::Value> = payloads_raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(payloads.len(), 3);
    assert_eq!(payloads[0]["payload"]["event"], "REQUEST_CHANGES");
    assert_eq!(payloads[0]["payload"]["body"], "");
    assert_eq!(
        payloads[0]["payload"]["comments"].as_array().unwrap().len(),
        1
    );
    assert_eq!(payloads[1]["payload"]["event"], "APPROVE");
    assert_eq!(payloads[1]["payload"]["body"], "");
    assert_eq!(
        payloads[1]["payload"]["comments"].as_array().unwrap().len(),
        0
    );
    assert_eq!(payloads[2]["payload"]["event"], "APPROVE");
    assert_eq!(payloads[2]["payload"]["body"], "Thanks for the fix, LGTM");
    assert_eq!(
        payloads[2]["payload"]["comments"].as_array().unwrap().len(),
        0
    );
    assert_eq!(payloads[2]["payload"]["commit_id"], new_pr1_head);

    Ok(())
}

#[test]
fn finish_releases_workspace_lock_so_navigation_succeeds_during_submission() -> Result<()> {
    let fx = StackFixture::new()?;

    // 1. Open PR #101 (checks out review/pr-101 with child review/pr-102).
    let open = fx.run_cli(&["--pr", "101", "open"], "", &[])?;
    assert!(
        open.status.success(),
        "open failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&open.stdout),
        String::from_utf8_lossy(&open.stderr)
    );

    // 2. Start `finish` on PR #101 using a pausing editor to simulate an in-flight submission.
    let ready_flag = fx._temp.path().join("editor-ready");
    let release_flag = fx._temp.path().join("editor-release");
    let pausing_editor = fx.bin_dir.join("pausing-editor");
    write_executable(
        &pausing_editor,
        &format!(
            r#"#!/bin/sh
touch "{ready}"
while [ ! -f "{release}" ]; do
    sleep 0.05
done
printf 'Approved while moving\n' > "$1"
"#,
            ready = ready_flag.display(),
            release = release_flag.display(),
        ),
    )?;

    let mut finish_cmd = Command::new(BIN);
    finish_cmd
        .current_dir(&fx.root)
        .env("PATH", fx.path_env())
        .env("ZED_WORKTREE_ROOT", &fx.root)
        .args(["--editor", pausing_editor.to_str().unwrap(), "finish"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut finish_child = finish_cmd.spawn().context("spawn finish")?;
    if let Some(mut stdin) = finish_child.stdin.take() {
        stdin.write_all(b"3\n1\n")?;
    }

    // Wait until the editor is running (workspace lock must already be released).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready_flag.exists() {
        if let Some(status) = finish_child.try_wait()? {
            let out = finish_child.wait_with_output()?;
            anyhow::bail!(
                "finish exited prematurely ({status}):\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for pausing editor to start"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    // 3. A second `finish` on the same PR is still blocked by the per-draft lock (not the workspace lock).
    let concurrent_same = fx.run_cli(&["finish"], "3\n2\n", &[])?;
    assert!(
        !concurrent_same.status.success(),
        "concurrent finish on the same PR should be blocked by its draft lock"
    );
    let concurrent_err = String::from_utf8_lossy(&concurrent_same.stderr);
    assert!(
        concurrent_err.contains("Another review command is using")
            && !concurrent_err.contains("scratch/zed-pr-review/workspace"),
        "expected per-draft lock error, got:\n{concurrent_err}"
    );

    // 4. Moving the workspace with `sf` (ctrl-shift-k) succeeds immediately while `finish` is in flight.
    let sf = fx.run_cli(&["sf"], "", &[])?;
    assert!(
        sf.status.success(),
        "sf failed while finish was in flight:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&sf.stdout),
        String::from_utf8_lossy(&sf.stderr)
    );
    let bookmarks_after_sf = jj_output(
        &fx.root,
        &["log", "--no-graph", "-r", "@", "-T", "bookmarks"],
    )?;
    assert!(
        bookmarks_after_sf.contains("review/pr-102"),
        "expected @ on review/pr-102, got: {bookmarks_after_sf}"
    );

    // 5. Release the editor and verify PR #101's submission completes even though @ moved to PR #102.
    fs::write(&release_flag, b"go")?;
    let finish_out = finish_child.wait_with_output().context("wait finish")?;
    assert!(
        finish_out.status.success(),
        "finish failed after moving workspace:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&finish_out.stdout),
        String::from_utf8_lossy(&finish_out.stderr)
    );

    let payloads_raw = fs::read_to_string(&fx.gh_payloads)?;
    let payloads: Vec<serde_json::Value> = payloads_raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0]["pr"], 101);
    assert_eq!(payloads[0]["payload"]["event"], "APPROVE");
    assert_eq!(payloads[0]["payload"]["body"], "Approved while moving");

    // Workspace remains on review/pr-102.
    let bookmarks_after_finish = jj_output(
        &fx.root,
        &["log", "--no-graph", "-r", "@", "-T", "bookmarks"],
    )?;
    assert!(
        bookmarks_after_finish.contains("review/pr-102"),
        "expected @ to stay on review/pr-102, got: {bookmarks_after_finish}"
    );

    Ok(())
}
