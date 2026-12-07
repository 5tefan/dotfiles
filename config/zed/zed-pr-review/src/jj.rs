//! Shared `jj` subprocess builders and revision identity validators.

use std::path::Path;
use std::process::Command;

use anyhow::{Result, ensure};

const SCRUBBED_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
];

/// Build a `jj` command with scrubbed Git environment variables and non-interactive paging.
pub(crate) fn jj_command(root: &Path, ignore_working_copy: bool) -> Command {
    let mut command = Command::new("jj");
    command
        .current_dir(root)
        .env("JJ_PAGER", "cat")
        .env("PAGER", "cat")
        .args(["--no-pager", "--color=never"]);
    if ignore_working_copy {
        command.arg("--ignore-working-copy");
    }
    for key in SCRUBBED_GIT_ENV {
        command.env_remove(key);
    }
    command
}

/// Build a read-only `jj` command pinned to the current operation (`--ignore-working-copy --at-operation=@`).
pub(crate) fn jj_readonly(root: &Path) -> Command {
    let mut command = jj_command(root, true);
    command.arg("--at-operation=@");
    command
}

/// Check whether `value` is a valid 40- or 64-character hexadecimal commit SHA.
pub(crate) fn is_valid_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validate that `value` is a 40- or 64-character hexadecimal commit SHA safe for
/// revset interpolation and positional arguments.
pub(crate) fn validate_sha(value: &str, label: &str) -> Result<()> {
    ensure!(is_valid_sha(value), "Invalid {label} SHA: {value}");
    Ok(())
}

/// Validate that `value` is a safe `jj` change ID (non-empty ASCII alphanumeric,
/// bounded length) before interpolating into `change_id("...")`.
pub(crate) fn validate_change_id(value: &str, label: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= 128 && value.bytes().all(|b| b.is_ascii_alphanumeric()),
        "Invalid {label} change ID: {value}"
    );
    Ok(())
}
