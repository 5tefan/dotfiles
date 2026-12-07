//! Rate-limit detection and adaptive polling backoff for GitHub API requests.

use serde_json::Value;
use std::time::Duration;

const LOW_QUOTA_THRESHOLD: u64 = 500;
const LOW_QUOTA_MIN_INTERVAL: Duration = Duration::from_secs(300);
const RATE_LIMIT_MIN_INTERVAL: Duration = Duration::from_secs(300);
const MAX_BACKOFF_INTERVAL: Duration = Duration::from_secs(900);
pub(super) const RATE_LIMIT_ERROR_MARKER: &str = "GitHub API rate limit exceeded";

/// Adaptive polling interval with exponential backoff on errors and automatic
/// throttling when GitHub GraphQL quota runs low or returns rate-limit errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PollBackoff {
    base: Duration,
    current: Duration,
}

impl PollBackoff {
    pub(crate) fn new(base: Duration) -> Self {
        Self {
            base,
            current: base,
        }
    }

    pub(crate) fn interval(&self) -> Duration {
        self.current
    }

    pub(crate) fn is_backed_off(&self) -> bool {
        self.current > self.base
    }

    pub(crate) fn record_success(&mut self, remaining_quota: Option<u64>) {
        if remaining_quota.is_some_and(|remaining| remaining < LOW_QUOTA_THRESHOLD) {
            self.current = self
                .base
                .saturating_mul(4)
                .max(LOW_QUOTA_MIN_INTERVAL)
                .min(MAX_BACKOFF_INTERVAL);
        } else {
            self.current = self.base;
        }
    }

    pub(crate) fn record_failure(&mut self, rate_limited: bool) {
        let doubled = self.current.saturating_mul(2);
        self.current = if rate_limited {
            doubled.max(RATE_LIMIT_MIN_INTERVAL)
        } else {
            doubled
        }
        .min(MAX_BACKOFF_INTERVAL);
    }
}

pub(crate) fn is_rate_limit_error(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}").to_ascii_lowercase();
    message.contains("rate limit") || message.contains("rate_limited")
}

/// Inspect a GraphQL JSON response for rate-limit errors and `data.rateLimit.remaining`.
pub(crate) fn graphql_rate_limit_status(response: &Value) -> (bool, Option<u64>) {
    let rate_limited = response
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| {
            errors.iter().any(|error| {
                error
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("RATE_LIMITED"))
                    || error
                        .get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|msg| msg.to_ascii_lowercase().contains("rate limit"))
            })
        });
    let remaining = response
        .get("data")
        .and_then(|d| d.get("rateLimit"))
        .and_then(|r| r.get("remaining"))
        .and_then(Value::as_u64);
    (rate_limited, remaining)
}

/// High-level, non-secret classification of a failed `gh`/`git` command's stderr.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandErrorKind {
    RateLimited,
    Auth,
    ClientError(u16),
    NetworkOrServer,
    Other,
}

fn contains_http_5xx(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let needle = b"http 5";
    bytes.windows(needle.len() + 2).any(|window| {
        window.starts_with(needle)
            && window[needle.len()].is_ascii_digit()
            && window[needle.len() + 1].is_ascii_digit()
    })
}

pub(crate) fn classify_stderr(stderr: &[u8]) -> CommandErrorKind {
    let text = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if text.contains("rate limit")
        || text.contains("rate_limited")
        || text.contains("http 429")
        || (text.contains("http 403") && text.contains("limit"))
    {
        return CommandErrorKind::RateLimited;
    }
    if text.contains("http 401")
        || text.contains("bad credentials")
        || text.contains("authentication failed")
        || text.contains("not logged into")
        || text.contains("gh auth login")
        || text.contains("requires authentication")
        || text.contains("could not read username")
    {
        return CommandErrorKind::Auth;
    }
    if text.contains("http 404") {
        return CommandErrorKind::ClientError(404);
    }
    if text.contains("http 422") {
        return CommandErrorKind::ClientError(422);
    }
    if text.contains("http 403") {
        return CommandErrorKind::ClientError(403);
    }
    if text.contains("http 400") {
        return CommandErrorKind::ClientError(400);
    }
    if contains_http_5xx(&text)
        || text.contains("connection refused")
        || text.contains("connection reset")
        || text.contains("timed out")
        || text.contains("timeout")
        || text.contains("could not resolve host")
        || text.contains("no such host")
        || text.contains("network is unreachable")
        || text.contains("temporary failure in name resolution")
        || text.contains("tls handshake")
        || text.contains("unexpected eof")
    {
        return CommandErrorKind::NetworkOrServer;
    }
    CommandErrorKind::Other
}

#[cfg(test)]
pub(super) fn stderr_indicates_rate_limit(stderr: &[u8]) -> bool {
    classify_stderr(stderr) == CommandErrorKind::RateLimited
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn poll_backoff_handles_errors_rate_limits_and_low_quota() {
        let mut backoff = PollBackoff::new(Duration::from_secs(60));
        assert_eq!(backoff.interval(), Duration::from_secs(60));
        assert!(!backoff.is_backed_off());

        // Normal failure doubles interval up to the 15-minute cap.
        backoff.record_failure(false);
        assert_eq!(backoff.interval(), Duration::from_secs(120));
        assert!(backoff.is_backed_off());

        // Rate-limit failure jumps to at least 5 minutes, then caps at 15 minutes.
        backoff.record_failure(true);
        assert_eq!(backoff.interval(), Duration::from_secs(300));
        backoff.record_failure(true);
        assert_eq!(backoff.interval(), Duration::from_secs(600));
        backoff.record_failure(true);
        assert_eq!(backoff.interval(), Duration::from_secs(900));

        // Healthy success resets to base; low remaining quota keeps polling throttled.
        backoff.record_success(Some(120));
        assert_eq!(backoff.interval(), Duration::from_secs(300));
        assert!(backoff.is_backed_off());
        backoff.record_success(Some(2500));
        assert_eq!(backoff.interval(), Duration::from_secs(60));
        assert!(!backoff.is_backed_off());

        assert!(stderr_indicates_rate_limit(
            b"gh: API rate limit exceeded for user ID 123 (HTTP 403)"
        ));
        assert!(stderr_indicates_rate_limit(b"HTTP 429: too many requests"));
        assert!(!stderr_indicates_rate_limit(b"gh: HTTP 404: Not Found"));

        let (rl, rem) = graphql_rate_limit_status(&json!({
            "data": { "rateLimit": { "remaining": 420 } },
            "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded" }]
        }));
        assert!(rl);
        assert_eq!(rem, Some(420));
    }

    #[test]
    fn classify_stderr_distinguishes_error_categories() {
        assert_eq!(
            classify_stderr(b"gh: API rate limit exceeded for user ID 123 (HTTP 403)"),
            CommandErrorKind::RateLimited
        );
        assert_eq!(
            classify_stderr(b"HTTP 429: too many requests"),
            CommandErrorKind::RateLimited
        );
        assert_eq!(
            classify_stderr(b"gh: Bad credentials (HTTP 401)"),
            CommandErrorKind::Auth
        );
        assert_eq!(
            classify_stderr(b"To get started with GitHub CLI, please run:  gh auth login"),
            CommandErrorKind::Auth
        );
        assert_eq!(
            classify_stderr(b"gh: Not Found (HTTP 404)"),
            CommandErrorKind::ClientError(404)
        );
        assert_eq!(
            classify_stderr(b"gh: Validation Failed (HTTP 422)"),
            CommandErrorKind::ClientError(422)
        );
        assert_eq!(
            classify_stderr(b"gh: Bad Gateway (HTTP 502)"),
            CommandErrorKind::NetworkOrServer
        );
        assert_eq!(
            classify_stderr(b"fatal: unable to access: Could not resolve host: github.com"),
            CommandErrorKind::NetworkOrServer
        );
        assert_eq!(
            classify_stderr(b"some unrelated failure"),
            CommandErrorKind::Other
        );
    }
}
