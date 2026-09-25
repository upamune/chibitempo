//! Parsing of command line values: JSON arguments, durations and timestamps.
//!
//! JSON arguments (`--input`, `--metadata`, `--data`, ...) are inline JSON,
//! `@path` (a file) or `-` (standard input). They are validated here and sent
//! to the server as the exact text given, so numbers and key order reach the
//! server unchanged.

use std::cell::Cell;
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::value::RawValue;

use super::error::{CliError, CliResult};

/// A validated JSON document, as the user wrote it.
pub type RawJson = Box<RawValue>;

/// Standard input can be read by only one argument per command.
#[derive(Debug, Default)]
pub struct Stdin {
    used: Cell<Option<&'static str>>,
}

impl Stdin {
    fn take(&self, flag: &'static str) -> CliResult<String> {
        if let Some(first) = self.used.get() {
            return Err(CliError::usage(format!(
                "{flag}: standard input was already read for {first}; use @file for one of them"
            )));
        }
        self.used.set(Some(flag));
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| CliError::usage(format!("{flag}: reading standard input: {e}")))?;
        Ok(text)
    }
}

/// Parses a JSON argument: inline JSON, `@path` or `-` (standard input).
pub fn json_arg(flag: &'static str, raw: &str, stdin: &Stdin) -> CliResult<RawJson> {
    if raw == "-" {
        let text = stdin.take(flag)?;
        return parse_json(flag, "standard input", &text);
    }
    if let Some(path) = raw.strip_prefix('@') {
        return json_file(flag, Path::new(path));
    }
    parse_json(flag, "the argument", raw)
}

/// Reads and validates a JSON file.
pub fn json_file(flag: &'static str, path: &Path) -> CliResult<RawJson> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| CliError::usage(format!("{flag}: reading {}: {e}", path.display())))?;
    parse_json(flag, &path.display().to_string(), &text)
}

/// Either `--input` (inline / @file / -) or `--input-file`.
pub fn json_arg_or_file(
    flag: &'static str,
    raw: Option<&str>,
    file: Option<&Path>,
    stdin: &Stdin,
) -> CliResult<Option<RawJson>> {
    match (raw, file) {
        (Some(_), Some(_)) => Err(CliError::usage(format!(
            "{flag} and {flag}-file are mutually exclusive"
        ))),
        (Some(raw), None) => json_arg(flag, raw, stdin).map(Some),
        (None, Some(path)) => json_file(flag, path).map(Some),
        (None, None) => Ok(None),
    }
}

fn parse_json(flag: &str, source: &str, text: &str) -> CliResult<RawJson> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage(format!(
            "{flag}: {source} is empty; expected a JSON value (use null for none)"
        )));
    }
    RawValue::from_string(trimmed.to_owned()).map_err(|e| {
        let mut msg = format!("{flag}: invalid JSON in {source}: {e}");
        let looks_like_text = trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '\'')
            && !matches!(trimmed, "true" | "false" | "null");
        if looks_like_text {
            msg.push_str(&format!(
                "; a JSON string needs double quotes, e.g. {flag} '\"{}\"'",
                trimmed.trim_matches('\'')
            ));
        }
        CliError::usage(msg)
    })
}

/// Parses a duration such as `500ms`, `30s`, `5m`, `1h30m`, `2d`; `0` is
/// zero. A bare number is refused (its unit would be a guess).
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let t = s.trim();
    if t == "0" {
        return Ok(Duration::ZERO);
    }
    if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{t:?} has no unit; write e.g. {t}s, {t}ms or {t}m"));
    }
    humantime::parse_duration(t)
        .map_err(|e| format!("invalid duration {t:?} ({e}); examples: 500ms, 30s, 5m, 1h30m, 2d"))
}

/// Parses an RFC 3339 timestamp (any offset; converted to UTC).
pub fn parse_timestamp(s: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(s.trim())
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| {
            format!("invalid timestamp {s:?} ({e}); expected RFC 3339, e.g. 2026-09-25T09:00:00Z")
        })
}

/// A timestamp as the API writes them (`2026-01-02T03:04:05.678Z`).
pub fn format_timestamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Whole milliseconds of `d`, for the API's `*_ms` fields.
pub fn millis(flag: &str, d: Duration) -> CliResult<i64> {
    i64::try_from(d.as_millis()).map_err(|_| CliError::usage(format!("{flag}: duration too large")))
}

/// Parses a duration given to an MCP tool: a string like `5m`, or an
/// integer number of milliseconds.
pub fn duration_value(name: &str, v: &serde_json::Value) -> CliResult<Duration> {
    match v {
        serde_json::Value::Number(n) => n.as_u64().map(Duration::from_millis).ok_or_else(|| {
            CliError::usage(format!(
                "{name}: expected a non-negative integer (milliseconds) or a string like \"30s\""
            ))
        }),
        serde_json::Value::String(s) => {
            parse_duration(s).map_err(|e| CliError::usage(format!("{name}: {e}")))
        }
        _ => Err(CliError::usage(format!(
            "{name}: expected a duration string like \"30s\" or integer milliseconds"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
        assert_eq!(parse_duration("1500ms"), Ok(Duration::from_millis(1500)));
        assert_eq!(parse_duration(" 5m "), Ok(Duration::from_secs(300)));
        assert_eq!(parse_duration("1h30m"), Ok(Duration::from_secs(5400)));
        assert_eq!(parse_duration("2d"), Ok(Duration::from_secs(172_800)));
        let err = parse_duration("10").expect_err("no unit");
        assert!(err.contains("10s"), "{err}");
        let err = parse_duration("soon").expect_err("junk");
        assert!(err.contains("examples"), "{err}");
        assert!(parse_duration("").is_err());
    }

    #[test]
    fn timestamps() {
        let t = parse_timestamp("2026-09-25T18:00:00+09:00").expect("valid");
        assert_eq!(format_timestamp(t), "2026-09-25T09:00:00.000Z");
        let err = parse_timestamp("tomorrow").expect_err("invalid");
        assert!(err.contains("RFC 3339"), "{err}");
    }

    #[test]
    fn inline_json_is_validated_and_kept_verbatim() {
        let stdin = Stdin::default();
        let v = json_arg(
            "--input",
            r#" {"b": 1, "a": 12345678901234567890123} "#,
            &stdin,
        )
        .expect("valid");
        assert_eq!(v.get(), r#"{"b": 1, "a": 12345678901234567890123}"#);
        let err = json_arg("--input", "{nope", &stdin).expect_err("invalid");
        assert_eq!(err.exit, super::super::error::Exit::Usage);
        assert!(
            err.message.starts_with("--input: invalid JSON"),
            "{}",
            err.message
        );
        let err = json_arg("--input", "hello", &stdin).expect_err("unquoted");
        assert!(err.message.contains(r#"'"hello"'"#), "{}", err.message);
        let err = json_arg("--input", "  ", &stdin).expect_err("empty");
        assert!(err.message.contains("empty"), "{}", err.message);
        assert_eq!(
            json_arg("--input", "null", &stdin).expect("null").get(),
            "null"
        );
    }

    #[test]
    fn json_files() {
        let dir = std::env::temp_dir().join(format!("chibitempo-input-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("in.json");
        std::fs::write(&path, "[1, 2]\n").expect("write");
        let stdin = Stdin::default();
        let arg = format!("@{}", path.display());
        assert_eq!(
            json_arg("--input", &arg, &stdin).expect("file").get(),
            "[1, 2]"
        );
        assert_eq!(
            json_arg_or_file("--input", None, Some(&path), &stdin)
                .expect("file")
                .expect("some")
                .get(),
            "[1, 2]"
        );
        let err = json_arg("--input", "@/nonexistent/x.json", &stdin).expect_err("missing");
        assert!(
            err.message.contains("/nonexistent/x.json"),
            "{}",
            err.message
        );
        assert!(json_arg_or_file("--input", Some("1"), Some(&path), &stdin).is_err());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn stdin_is_read_once() {
        let stdin = Stdin::default();
        stdin.used.set(Some("--input"));
        let err = json_arg("--metadata", "-", &stdin).expect_err("second use");
        assert!(
            err.message.contains("already read for --input"),
            "{}",
            err.message
        );
    }

    #[test]
    fn mcp_durations() {
        use serde_json::json;
        assert_eq!(
            duration_value("timeout", &json!(1500)).expect("ms"),
            Duration::from_millis(1500)
        );
        assert_eq!(
            duration_value("timeout", &json!("2m")).expect("str"),
            Duration::from_secs(120)
        );
        assert!(duration_value("timeout", &json!(-1)).is_err());
        assert!(duration_value("timeout", &json!(true)).is_err());
    }
}
