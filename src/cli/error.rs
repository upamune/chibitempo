//! Errors of the command line client: their exit codes and their JSON form.
//!
//! Every failure maps to one documented exit code (see [`Exit`]) and to a
//! machine readable `code`: the server's problem code (`not_found`,
//! `invalid_state`, ...) when the server answered with an RFC 9457 problem,
//! otherwise one of the client's own codes (`usage`, `connection_failed`,
//! `run_failed`, `wait_timeout`, ...).

use serde_json::{Map, Value, json};

/// Process exit codes. Stable: scripts and agents branch on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Exit {
    /// Success.
    Ok = 0,
    /// An awaited run failed or was cancelled.
    RunFailed = 1,
    /// Invalid arguments or input, or the server rejected the request as
    /// invalid (400, 405, 413).
    Usage = 2,
    /// The run, schedule or endpoint does not exist (404).
    NotFound = 3,
    /// Conflict with the current state (409: `invalid_state`, `lease_lost`,
    /// `step_conflict`, `idempotency_conflict`; `schedule create` of an
    /// existing schedule).
    Conflict = 4,
    /// Missing or wrong token (401), or the request was refused (403).
    Auth = 5,
    /// Server or transport error: 5xx, 408, 429, a redirect, connection
    /// refused, a request timed out, an unexpected response (for a write
    /// that succeeded nonetheless, the code is `response_unreadable`).
    Server = 6,
    /// A wait (or `--command-timeout`) ended before the awaited runs finished.
    Timeout = 124,
}

impl Exit {
    pub fn code(self) -> u8 {
        self as u8
    }

    /// Every exit code with its meaning, for `guide` and `commands --json`.
    pub const TABLE: [(Exit, &'static str); 8] = [
        (Exit::Ok, "success"),
        (
            Exit::RunFailed,
            "an awaited run failed or was cancelled (run execute / result / wait)",
        ),
        (
            Exit::Usage,
            "invalid arguments or input, or the server rejected the request (400 invalid_request, 405, 413)",
        ),
        (Exit::NotFound, "not found (404)"),
        (
            Exit::Conflict,
            "conflict (409 invalid_state / lease_lost / step_conflict / idempotency_conflict, schedule already exists)",
        ),
        (Exit::Auth, "unauthorized or forbidden (401 / 403)"),
        (
            Exit::Server,
            "server or transport error (5xx, 408, 429, a redirect, connection refused, request timeout, bad response; code response_unreadable: the write succeeded, do not repeat it)",
        ),
        (
            Exit::Timeout,
            "a wait or --command-timeout ended before the awaited runs finished (they keep running)",
        ),
    ];
}

/// Exit code for an HTTP error status.
pub fn exit_for_status(status: u16) -> Exit {
    match status {
        400 | 405 | 413 | 414 | 415 | 422 | 431 => Exit::Usage,
        401 | 403 => Exit::Auth,
        404 | 410 => Exit::NotFound,
        409 => Exit::Conflict,
        408 | 429 => Exit::Server,
        s if (400..500).contains(&s) => Exit::Usage,
        _ => Exit::Server,
    }
}

/// A failed command.
#[derive(Debug, Clone)]
pub struct CliError {
    /// Machine readable code (the server's `code`, or a client code).
    pub code: String,
    /// HTTP status of the server's answer, if there was one.
    pub status: Option<u16>,
    /// Human readable explanation.
    pub message: String,
    pub exit: Exit,
    /// Further members of the JSON error object: the rest of the server's
    /// problem (`type`, `title`, `detail`, `run_id`), or client details such
    /// as the `run_id` of a failed run.
    pub details: Box<Map<String, Value>>,
}

pub type CliResult<T> = Result<T, CliError>;

impl CliError {
    pub fn new(exit: Exit, code: impl Into<String>, message: impl Into<String>) -> Self {
        CliError {
            code: code.into(),
            status: None,
            message: message.into(),
            exit,
            details: Box::default(),
        }
    }

    /// Invalid arguments or input (exit 2).
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(Exit::Usage, "usage", message)
    }

    /// A problem with the CLI configuration file or a token file (exit 2).
    pub fn config(message: impl Into<String>) -> Self {
        Self::new(Exit::Usage, "config", message)
    }

    /// The server could not be reached or answered unexpectedly (exit 6).
    pub fn transport(code: &str, message: impl Into<String>) -> Self {
        Self::new(Exit::Server, code, message)
    }

    /// Adds a member to the JSON error object.
    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.details.insert(key.to_owned(), value.into());
        self
    }

    /// An error answer of the server. RFC 9457 problems are passed through;
    /// anything else becomes an `http_error`.
    pub fn from_response(status: u16, body: &[u8]) -> Self {
        let exit = exit_for_status(status);
        let problem = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| match v {
                Value::Object(map) if map.get("code").is_some_and(Value::is_string) => Some(map),
                _ => None,
            });
        match problem {
            Some(mut map) => {
                let code = map
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("http_error")
                    .to_owned();
                let message = map
                    .get("detail")
                    .and_then(Value::as_str)
                    .or_else(|| map.get("title").and_then(Value::as_str))
                    .unwrap_or("request failed")
                    .to_owned();
                map.remove("code");
                map.remove("status");
                CliError {
                    code,
                    status: Some(status),
                    message,
                    exit,
                    details: Box::new(map),
                }
            }
            None => {
                let text = String::from_utf8_lossy(body);
                let text = text.trim();
                let message = if text.is_empty() {
                    format!("the server answered HTTP {status}")
                } else {
                    format!("the server answered HTTP {status}: {}", truncate(text, 300))
                };
                CliError {
                    code: "http_error".to_owned(),
                    status: Some(status),
                    message,
                    exit,
                    details: Box::default(),
                }
            }
        }
    }

    /// `{"error": {"code", "status", "message", ...}}`.
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("code".to_owned(), Value::from(self.code.as_str()));
        obj.insert("status".to_owned(), json!(self.status));
        obj.insert("message".to_owned(), Value::from(self.message.as_str()));
        for (k, v) in self.details.iter() {
            obj.entry(k.clone()).or_insert_with(|| v.clone());
        }
        json!({ "error": obj })
    }

    /// One line for text output.
    pub fn to_text(&self) -> String {
        match self.status {
            Some(status) => format!("{} ({}, HTTP {status})", self.message, self.code),
            None => format!("{} ({})", self.message, self.code),
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_text())
    }
}

impl std::error::Error for CliError {}

/// `s` cut to at most `max` characters, with an ellipsis if it was longer.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_documented_exit_codes() {
        assert_eq!(exit_for_status(400), Exit::Usage);
        assert_eq!(exit_for_status(401), Exit::Auth);
        assert_eq!(exit_for_status(403), Exit::Auth);
        assert_eq!(exit_for_status(404), Exit::NotFound);
        assert_eq!(exit_for_status(405), Exit::Usage);
        assert_eq!(exit_for_status(408), Exit::Server);
        assert_eq!(exit_for_status(409), Exit::Conflict);
        assert_eq!(exit_for_status(413), Exit::Usage);
        assert_eq!(exit_for_status(429), Exit::Server);
        assert_eq!(exit_for_status(500), Exit::Server);
        assert_eq!(exit_for_status(503), Exit::Server);
        assert_eq!(Exit::Timeout.code(), 124);
        assert_eq!(Exit::RunFailed.code(), 1);
    }

    #[test]
    fn problems_pass_through() {
        let body = br#"{"type":"https://chibitempo.dev/problems/idempotency_conflict","title":"Conflict","status":409,"detail":"key taken","code":"idempotency_conflict","run_id":"r1"}"#;
        let e = CliError::from_response(409, body);
        assert_eq!(e.exit, Exit::Conflict);
        assert_eq!(e.code, "idempotency_conflict");
        assert_eq!(e.message, "key taken");
        let v = e.to_json();
        assert_eq!(v["error"]["code"], "idempotency_conflict");
        assert_eq!(v["error"]["status"], 409);
        assert_eq!(v["error"]["message"], "key taken");
        assert_eq!(v["error"]["run_id"], "r1");
        assert_eq!(v["error"]["title"], "Conflict");
        assert_eq!(v["error"]["detail"], "key taken");
    }

    #[test]
    fn other_error_bodies_become_http_errors() {
        let e = CliError::from_response(502, b"<html>Bad Gateway</html>");
        assert_eq!(e.code, "http_error");
        assert_eq!(e.exit, Exit::Server);
        assert!(e.message.contains("502"), "{}", e.message);
        let e = CliError::from_response(404, b"");
        assert_eq!(e.exit, Exit::NotFound);
        assert_eq!(e.to_json()["error"]["status"], 404);
    }

    #[test]
    fn client_errors_have_a_null_status() {
        let v = CliError::usage("bad").with("hint", "try this").to_json();
        assert_eq!(v["error"]["code"], "usage");
        assert!(v["error"]["status"].is_null());
        assert_eq!(v["error"]["hint"], "try this");
    }

    #[test]
    fn truncation_counts_characters() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcd", 3), "ab…");
        assert_eq!(truncate("日本語テキスト", 4), "日本語…");
    }
}
