//! Subprocess builders, background deadline enforcement, and safe I/O runners.

use super::parse::validate_sha;
use super::rate_limit::{CommandErrorKind, RATE_LIMIT_ERROR_MARKER, classify_stderr};
use anyhow::{Context, Result, bail, ensure};
use std::cell::Cell;
use std::fs;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const FOREGROUND_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

thread_local! {
    static BACKGROUND_COMMAND_TIMEOUT: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// Limit gh reads and Git fetches through the shared runner to 60 seconds each on
/// the current thread. Other threads and foreground commands are unaffected.
/// Nested scopes restore the previous deadline setting, including when `work`
/// returns an error or unwinds.
/// This is a per-command limit, not a deadline for the entire closure.
pub fn with_background_deadlines<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    with_background_timeout(Duration::from_secs(60), work)
}

fn with_background_timeout<T>(timeout: Duration, work: impl FnOnce() -> Result<T>) -> Result<T> {
    struct RestoreTimeout(Option<Duration>);
    impl Drop for RestoreTimeout {
        fn drop(&mut self) {
            BACKGROUND_COMMAND_TIMEOUT.set(self.0);
        }
    }
    let _restore = RestoreTimeout(BACKGROUND_COMMAND_TIMEOUT.replace(Some(timeout)));
    work()
}

pub(super) fn clear_git_context(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
}

/// Resolve the workspace containing `directory` without snapshotting current work.
pub fn workspace_root(directory: &Path) -> Result<PathBuf> {
    let directory = directory
        .canonicalize()
        .context("Cannot resolve review directory")?;
    command_path(
        run(jj_command(&directory).arg("root"), "resolve jj root")?,
        &directory,
    )
}

/// Resolve the Git object store without importing refs or changing the working copy.
pub fn workspace_git_dir(root: &Path) -> Result<PathBuf> {
    command_path(
        run(
            jj_command(root).args(["git", "root"]),
            "resolve jj Git directory",
        )?,
        root,
    )
}

// The random directory reserves a namespace for this operation, even across processes.
// Refs/bookmarks intentionally outlive it, so both PR objects and previous work remain reachable.
pub(super) fn transport_token(git_dir: &Path) -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("zed-pr-review-")
        .rand_bytes(16)
        .tempdir_in(git_dir)
        .context("Cannot reserve a unique namespace in jj's Git directory")
}

pub(super) fn jj_workspace_command(directory: &Path) -> Command {
    let mut command = crate::jj::jj_command(directory, false);
    clear_git_context(&mut command);
    command.args([
        "--config",
        "snapshot.auto-update-stale=false",
        "--config",
        "git.abandon-unreachable-commits=false",
    ]);
    command
}

pub(super) fn jj_command(directory: &Path) -> Command {
    let mut command = crate::jj::jj_command(directory, true);
    clear_git_context(&mut command);
    command
}

pub(super) fn gh_command(directory: &Path, host: Option<&str>) -> Command {
    let mut command = Command::new("gh");
    clear_git_context(&mut command);
    command
        .current_dir(directory)
        .env_remove("GH_REPO")
        .env_remove("GH_DEBUG")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(host) = host {
        command.env("GH_HOST", host);
    }
    command
}

/// Capture the recorded working-copy commit without snapshotting or importing refs.
pub fn checkout_sha(root: &Path) -> Result<String> {
    let sha = text(run(
        jj_command(root).args(["log", "-r", "@", "--no-graph", "-T", "commit_id"]),
        "read the exact jj @ commit",
    )?)?;
    let sha = sha.trim();
    validate_sha(sha)?;
    Ok(sha.to_ascii_lowercase())
}

pub(super) fn command_path(bytes: Vec<u8>, relative_to: &Path) -> Result<PathBuf> {
    let path = text(bytes)?;
    let path = path.trim_end_matches(['\r', '\n']);
    ensure!(
        !path.is_empty() && !path.contains(['\r', '\n', '\0']),
        "Command returned an invalid repository path"
    );
    let path = Path::new(path);
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        relative_to.join(path)
    };
    let path = path
        .canonicalize()
        .context("Cannot resolve repository path")?;
    ensure!(path.is_dir(), "Repository path is not a directory");
    Ok(path)
}

pub(super) fn text(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).context("Command output was not UTF-8")
}

pub(super) fn background_timeout_for(command: &Command) -> Option<Duration> {
    let timeout = BACKGROUND_COMMAND_TIMEOUT.get()?;
    let program = Path::new(command.get_program()).file_name()?;
    // Local Git/jj inspection remains on the blocking fast path. Only gh and Git
    // fetch can perform network transport through this shared runner.
    let network = program == "gh"
        || program == "gh.exe"
        || ((program == "git" || program == "git.exe")
            && command.get_args().any(|arg| arg == "fetch"));
    network.then_some(timeout)
}

fn command_timeout_for(command: &Command) -> Duration {
    background_timeout_for(command).unwrap_or(FOREGROUND_COMMAND_TIMEOUT)
}

#[cfg(unix)]
fn run_kill(args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    match Command::new("kill")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Command::new("/bin/kill")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
        other => other,
    }
}

fn stop_background_child(child: &mut Child) {
    #[cfg(unix)]
    {
        // The child is the leader of a fresh process group. Kill its transport and
        // credential helpers too; killing only Git/gh can leave those running.
        let pgid = format!("-{}", child.id());
        let _ = run_kill(&["-KILL", "--", &pgid]);
    }
    // Also cover platforms without process groups and failures of the group kill.
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
fn run_background(command: &mut Command, operation: &str, timeout: Duration) -> Result<Vec<u8>> {
    run_background_with_stdin(command, None, operation, timeout)
}

fn run_background_with_stdin(
    command: &mut Command,
    stdin: Option<fs::File>,
    operation: &str,
    timeout: Duration,
) -> Result<Vec<u8>> {
    Ok(run_timed_output(command, stdin, operation, timeout, false)?.unwrap_or_default())
}

fn run_timed_output(
    command: &mut Command,
    stdin: Option<fs::File>,
    operation: &str,
    timeout: Duration,
    allow_exit_1: bool,
) -> Result<Option<Vec<u8>>> {
    // Anonymous files avoid pipe-buffer deadlocks and waiting for EOF from helpers
    // that inherited stdout/stderr. Never include their contents in command errors.
    let mut stdout = tempfile::tempfile().context("Cannot capture command output")?;
    let mut stderr = tempfile::tempfile().context("Cannot capture command errors")?;
    command
        .stdin(match stdin {
            Some(file) => Stdio::from(file),
            None => Stdio::null(),
        })
        .stdout(
            stdout
                .try_clone()
                .context("Cannot capture command output")?,
        )
        .stderr(
            stderr
                .try_clone()
                .context("Cannot capture command errors")?,
        );
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let start = Instant::now();
    let mut child = command
        .spawn()
        .with_context(|| format!("Cannot {operation}; is the required executable installed?"))?;
    let mut interval = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                stop_background_child(&mut child);
                return Err(error).with_context(|| format!("Cannot wait to {operation}"));
            }
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            stop_background_child(&mut child);
            bail!("Cannot {operation}: command timed out after {timeout:?}");
        }
        std::thread::sleep(interval.min(remaining));
        interval = (interval * 2).min(Duration::from_millis(100));
    };
    if allow_exit_1 && status.code() == Some(1) {
        return Ok(None);
    }
    // Check status before reading potentially large output from a failed command.
    let mut stderr_sample = Vec::new();
    if !status.success() && stderr.rewind().is_ok() {
        let _ = Read::take(stderr, 4096).read_to_end(&mut stderr_sample);
    }
    successful_output(
        Output {
            status,
            stdout: Vec::new(),
            stderr: stderr_sample,
        },
        operation,
    )?;
    stdout.rewind().context("Cannot read command output")?;
    let mut bytes = Vec::new();
    stdout
        .read_to_end(&mut bytes)
        .context("Cannot read command output")?;
    Ok(Some(bytes))
}

pub(super) fn run(command: &mut Command, operation: &str) -> Result<Vec<u8>> {
    let timeout = command_timeout_for(command);
    run_background_with_stdin(command, None, operation, timeout)
}

/// Run a local command where exit code 1 means "no match / not found" (for example,
/// `git config` when no matching keys exist).
pub(super) fn run_allow_exit_1(command: &mut Command, operation: &str) -> Result<Option<Vec<u8>>> {
    let timeout = command_timeout_for(command);
    run_timed_output(command, None, operation, timeout, true)
}

pub(super) fn run_with_input(
    command: &mut Command,
    input: &[u8],
    operation: &str,
) -> Result<Vec<u8>> {
    let mut stdin = tempfile::tempfile().context("Cannot buffer command input")?;
    stdin
        .write_all(input)
        .context("Cannot buffer command input")?;
    stdin.rewind().context("Cannot rewind command input")?;
    let timeout = command_timeout_for(command);
    run_background_with_stdin(command, Some(stdin), operation, timeout)
}

pub(super) fn successful_output(output: Output, operation: &str) -> Result<Vec<u8>> {
    // gh stderr/debug output can contain authentication data; do not attach it to errors.
    if !output.status.success() {
        match classify_stderr(&output.stderr) {
            CommandErrorKind::RateLimited => bail!(
                "Cannot {operation}: {RATE_LIMIT_ERROR_MARKER} (exit status {})",
                output.status
            ),
            CommandErrorKind::Auth => bail!(
                "Cannot {operation}: authentication failed; run `gh auth status` (exit status {})",
                output.status
            ),
            CommandErrorKind::ClientError(code) => bail!(
                "Cannot {operation}: HTTP {code} client error (exit status {})",
                output.status
            ),
            CommandErrorKind::NetworkOrServer => bail!(
                "Cannot {operation}: network or server error (exit status {})",
                output.status
            ),
            CommandErrorKind::Other => {
                bail!("Cannot {operation} (exit status {})", output.status)
            }
        }
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_deadlines_are_scoped_and_thread_local() -> Result<()> {
        assert_eq!(BACKGROUND_COMMAND_TIMEOUT.get(), None);
        let value = with_background_deadlines(|| {
            assert_eq!(
                BACKGROUND_COMMAND_TIMEOUT.get(),
                Some(Duration::from_secs(60))
            );
            assert_eq!(
                std::thread::spawn(|| BACKGROUND_COMMAND_TIMEOUT.get())
                    .join()
                    .unwrap(),
                None
            );
            let value = with_background_timeout(Duration::from_millis(100), || {
                assert_eq!(
                    BACKGROUND_COMMAND_TIMEOUT.get(),
                    Some(Duration::from_millis(100))
                );
                Ok(42)
            })?;
            assert_eq!(
                BACKGROUND_COMMAND_TIMEOUT.get(),
                Some(Duration::from_secs(60))
            );
            Ok(value)
        })?;
        assert_eq!(value, 42);
        assert_eq!(BACKGROUND_COMMAND_TIMEOUT.get(), None);
        let failed: Result<()> = with_background_deadlines(|| bail!("scope failure"));
        assert!(failed.is_err());
        assert_eq!(BACKGROUND_COMMAND_TIMEOUT.get(), None);
        let panicked = std::panic::catch_unwind(|| {
            with_background_deadlines(|| -> Result<()> { panic!("scope unwind") })
        });
        assert!(panicked.is_err());
        assert_eq!(BACKGROUND_COMMAND_TIMEOUT.get(), None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn background_runner_captures_output_without_pipe_deadlocks() -> Result<()> {
        let output = run_background(
            Command::new("sh").args([
                "-c",
                "printf 'captured output'; printf 'private stderr' >&2",
            ]),
            "read test output",
            Duration::from_secs(2),
        )?;
        assert_eq!(output, b"captured output");
        let output = run_background(
            Command::new("sh").args(["-c",
                "dd if=/dev/zero bs=65536 count=4 2>/dev/null; dd if=/dev/zero bs=65536 count=4 1>&2 2>/dev/null"]),
            "read large test output", Duration::from_secs(2),
        )?;
        assert_eq!(output, vec![0; 262144]);
        let error = run_background(
            Command::new("sh")
                .env("PRIVATE_TEST_VALUE", "secret environment")
                .args([
                    "-c",
                    "printf 'secret stdout'; printf '%s' \"$PRIVATE_TEST_VALUE\" >&2; exit 7",
                    "secret argument",
                ]),
            "run failing test",
            Duration::from_secs(2),
        )
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("exit status"), "{error}");
        for secret in [
            "secret stdout",
            "secret environment",
            "secret argument",
            "PRIVATE_TEST_VALUE",
        ] {
            assert!(!error.contains(secret), "{error}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn background_runner_times_out_and_kills_the_process_group() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pid_file = temp.path().join("leader-pid");
        let survivor_file = temp.path().join("surviving-helper");
        let start = Instant::now();
        let error = run_background(
            Command::new("sh")
                .env("PRIVATE_TEST_VALUE", "secret timeout environment")
                .args(["-c", "printf '%s' \"$$\" > \"$1\"; printf '%s' \"$PRIVATE_TEST_VALUE\" >&2; (sleep 0.4; printf leaked > \"$2\") & wait", "secret timeout argument"])
                .arg(&pid_file).arg(&survivor_file),
            "run sleeping test", Duration::from_millis(100),
        ).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        let error = format!("{error:#}");
        assert!(error.contains("timed out after 100ms"), "{error}");
        assert!(!error.contains("secret"), "{error}");
        assert!(!error.contains("PRIVATE_TEST_VALUE"), "{error}");
        let pid = fs::read_to_string(pid_file)?.parse::<u32>()?;
        assert!(
            !run_kill(&["-0", "--", &pid.to_string()])?.success(),
            "the direct child must be reaped"
        );
        // A kill of only the leader would let the helper finish and write this file.
        // Avoid probing orphan zombies: some test environments reap them slowly.
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !survivor_file.exists(),
            "the descendant survived the timeout"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn run_with_input_delivers_stdin_and_respects_background_timeout() -> Result<()> {
        let echoed = run_with_input(
            &mut Command::new("cat"),
            b"{\"query\":\"{ viewer { login } }\"}",
            "echo graphql input",
        )?;
        assert_eq!(echoed, b"{\"query\":\"{ viewer { login } }\"}");

        let mut stdin = tempfile::tempfile()?;
        stdin.write_all(b"payload")?;
        stdin.rewind()?;
        let start = Instant::now();
        let error = run_background_with_stdin(
            Command::new("sh").args(["-c", "sleep 2"]),
            Some(stdin),
            "read hanging graphql",
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(format!("{error:#}").contains("timed out after 100ms"));
        Ok(())
    }
}
