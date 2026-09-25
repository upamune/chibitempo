//! Parsing of command line values: JSON arguments, durations and timestamps.
//!
//! JSON arguments (`--input`, `--metadata`, `--data`, ...) are inline JSON,
//! `@path` (a file) or `-` (standard input). They are validated here and sent
//! to the server as the exact text given, so numbers and key order reach the
//! server unchanged. Validation applies the limits of the client's response
//! parser, so that whatever is sent can be read back: numbers within the
//! range of a 64-bit float and at most [`MAX_JSON_DEPTH`] levels of nesting.

use std::cell::Cell;
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::value::RawValue;

use super::error::{CliError, CliResult};

/// A validated JSON document, as the user wrote it.
pub type RawJson = Box<RawValue>;

/// Deepest nesting of a JSON argument. Responses embed arguments up to four
/// levels down (`{"items": [{"data": {...}}]}`) and serde_json reads at most
/// 127 levels, so anything deeper could be sent but not read back.
pub const MAX_JSON_DEPTH: usize = 120;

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
    let raw = RawValue::from_string(trimmed.to_owned()).map_err(|e| {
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
    })?;
    let depth = json_depth(raw.get());
    if depth > MAX_JSON_DEPTH {
        return Err(CliError::usage(format!(
            "{flag}: the JSON in {source} is nested {depth} levels deep; at most \
             {MAX_JSON_DEPTH} are allowed (the client could not read it back)"
        )));
    }
    // What the response parser accepts: numbers must fit a 64-bit float.
    if let Err(e) = serde_json::from_str::<serde_json::Value>(raw.get()) {
        return Err(CliError::usage(format!(
            "{flag}: the JSON in {source} could not be read back by this client ({e}); \
             send numbers beyond the range of a 64-bit float as strings"
        )));
    }
    Ok(raw)
}

/// Deepest nesting of arrays and objects in valid JSON text.
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max) = (0usize, 0usize);
    let (mut in_string, mut escaped) = (false, false);
    for b in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                max = max.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    max
}

/// Units of durations and their length in milliseconds.
const UNITS: [(&str, u64); 5] = [
    ("ms", 1),
    ("s", 1000),
    ("m", 60_000),
    ("h", 3_600_000),
    ("d", 86_400_000),
];

/// Parses a duration: whole numbers with the units `ms`, `s`, `m`, `h` and
/// `d` (lower case), compound allowed with each unit at most once, largest
/// first, e.g. `500ms`, `30s`, `5m`, `1h30m`, `2d`; `0` is zero. Anything
/// else is refused rather than guessed: a bare number (its unit would be a
/// guess), `5M` (months? minutes?), `1.5h`, `1 hour`, `1h1h`, `30m1h`.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let t = s.trim();
    if t == "0" {
        return Ok(Duration::ZERO);
    }
    if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
        return Err(no_unit(t));
    }
    let invalid = || {
        format!(
            "invalid duration {t:?}: use whole numbers with the units ms, s, m, h or d \
             (lower case), e.g. 500ms, 30s, 5m, 1h30m, 2d"
        )
    };
    let too_large = || format!("duration {t:?} is too large");
    if t.is_empty() {
        return Err(invalid());
    }
    let mut total: u64 = 0;
    let mut rest = t;
    // Index in UNITS of the previous unit: the next one must be smaller.
    let mut previous = UNITS.len();
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let (number, tail) = rest.split_at(digits);
        let letters = tail.bytes().take_while(u8::is_ascii_alphabetic).count();
        let (unit, tail) = tail.split_at(letters);
        let Some(index) = UNITS.iter().position(|(u, _)| *u == unit) else {
            return Err(invalid());
        };
        if number.is_empty() {
            return Err(invalid());
        }
        if index >= previous {
            return Err(format!(
                "invalid duration {t:?}: give each unit at most once, largest first \
                 (e.g. 1h30m, 2m30s, 1s500ms)"
            ));
        }
        previous = index;
        let n: u64 = number.parse().map_err(|_| too_large())?;
        total = n
            .checked_mul(UNITS[index].1)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(too_large)?;
        rest = tail;
    }
    Ok(Duration::from_millis(total))
}

/// The error for a number without a unit.
fn no_unit(t: &str) -> String {
    format!("{t:?} has no unit; write e.g. {t}s, {t}ms or {t}m (units: ms, s, m, h, d)")
}

/// A duration as this module parses it, compactly: whole seconds and more in
/// the largest units (`1h30m`, `45s`, `2d`), less than a minute with a
/// fraction of a second in milliseconds (`3500ms`), and otherwise every unit
/// down to milliseconds (`1m30s500ms`). Sub-millisecond parts are dropped.
pub fn format_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms == 0 {
        return "0s".to_owned();
    }
    if !ms.is_multiple_of(1000) && ms < 60_000 {
        return format!("{ms}ms");
    }
    let mut left = ms;
    let mut out = String::new();
    for (unit, size) in UNITS.iter().rev() {
        let size = u128::from(*size);
        if left >= size {
            out.push_str(&format!("{}{unit}", left / size));
            left %= size;
        }
    }
    out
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

/// Parses a duration given to an MCP tool: a string like `"5m"`, as
/// [`parse_duration`] reads it. A number is refused like a string without a
/// unit (its unit would be a guess), except `0`; so is an integral float
/// such as `60.0`.
pub fn duration_value(name: &str, v: &serde_json::Value) -> CliResult<Duration> {
    let expected = || {
        CliError::usage(format!(
            "{name}: expected a duration string such as \"30s\", \"5m\" or \"1h30m\" (units: \
             ms, s, m, h, d)"
        ))
    };
    match v {
        serde_json::Value::Number(n) => {
            let whole = n.as_u64().or_else(|| {
                n.as_f64()
                    .filter(|f| *f >= 0.0 && f.fract() == 0.0 && *f < 9.0e15)
                    .map(|f| f as u64)
            });
            match whole {
                Some(0) => Ok(Duration::ZERO),
                Some(n) => Err(CliError::usage(format!(
                    "{name}: {}",
                    no_unit(&n.to_string())
                ))),
                None => Err(expected()),
            }
        }
        serde_json::Value::String(s) => {
            parse_duration(s).map_err(|e| CliError::usage(format!("{name}: {e}")))
        }
        _ => Err(expected()),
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
        assert_eq!(parse_duration("0s"), Ok(Duration::ZERO));
        assert_eq!(
            parse_duration("1d2h3m4s5ms"),
            Ok(Duration::from_millis(93_784_005))
        );
        let err = parse_duration("10").expect_err("no unit");
        assert!(
            err.contains("10s") && err.contains("ms, s, m, h, d"),
            "{err}"
        );
        let err = parse_duration("soon").expect_err("junk");
        assert!(err.contains("ms, s, m, h or d"), "{err}");
        assert!(parse_duration("").is_err());
    }

    /// Only the documented units, in lower case: `5M` is neither five months
    /// nor five minutes, and humantime's other spellings are refused.
    #[test]
    fn durations_are_strict() {
        for bad in [
            "5M",
            "1y",
            "5mo",
            "1w",
            "2S",
            "1H",
            "1.5h",
            "1 hour",
            "5 minutes",
            "1h 30m",
            "1h30",
            "h",
            "-5s",
            "+5s",
            "5sec",
            "1e3ms",
            "5µs",
            "30s!",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad} was accepted");
        }
        for huge in ["99999999999999999999d", "500000000000000d"] {
            let err = parse_duration(huge).expect_err("overflow");
            assert!(err.contains("too large"), "{err}");
        }
    }

    /// Each unit at most once, largest first: `1h1h` is not 2h, `30m1h` is
    /// not 1h30m (a typo either way).
    #[test]
    fn duration_units_are_unique_and_ordered() {
        for bad in [
            "1h1h", "30m1h", "1s1s", "5ms1s", "1d2d", "1m1h30m", "1s0ms0s",
        ] {
            let err = parse_duration(bad).expect_err(bad);
            assert!(err.contains("at most once, largest first"), "{bad}: {err}");
        }
        assert_eq!(parse_duration("1s500ms"), Ok(Duration::from_millis(1500)));
        assert_eq!(
            parse_duration("2d1ms"),
            Ok(Duration::from_millis(172_800_001))
        );
    }

    #[test]
    fn durations_are_formatted_compactly_and_parse_back() {
        for (ms, text) in [
            (0, "0s"),
            (1, "1ms"),
            (500, "500ms"),
            (3500, "3500ms"),
            (59_999, "59999ms"),
            (3000, "3s"),
            (90_000, "1m30s"),
            (90_500, "1m30s500ms"),
            (5_400_000, "1h30m"),
            (172_800_000, "2d"),
            (93_784_005, "1d2h3m4s5ms"),
        ] {
            let d = Duration::from_millis(ms);
            assert_eq!(format_duration(d), text);
            assert_eq!(parse_duration(text), Ok(d), "{text}");
        }
        assert_eq!(format_duration(Duration::from_micros(1500)), "1ms");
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

    /// Arguments the client could not read back in a response are refused
    /// before anything is sent.
    #[test]
    fn json_beyond_the_response_parser_is_refused() {
        let stdin = Stdin::default();
        let err = json_arg("--input", r#"{"x": 1e400}"#, &stdin).expect_err("range");
        assert_eq!(err.exit, super::super::error::Exit::Usage);
        assert!(err.message.contains("64-bit float"), "{}", err.message);
        assert!(json_arg("--input", "-1e400", &stdin).is_err());
        // Big integers and precise decimals are fine, and sent verbatim.
        let text = "[12345678901234567890123, 0.1000000000000000055511]";
        assert_eq!(json_arg("--input", text, &stdin).expect("big").get(), text);
        let deep = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        json_arg("--input", &deep(MAX_JSON_DEPTH), &stdin).expect("at the limit");
        let err = json_arg("--input", &deep(MAX_JSON_DEPTH + 1), &stdin).expect_err("deep");
        assert!(err.message.contains("nested 121 levels"), "{}", err.message);
        let err = json_arg("--metadata", &deep(200), &stdin).expect_err("deeper");
        assert!(err.message.starts_with("--metadata:"), "{}", err.message);
        // Brackets and escaped quotes inside strings do not count.
        let text = format!(r#"{{"s": "\"{}"}}"#, "[".repeat(300));
        json_arg("--input", &text, &stdin).expect("brackets in a string");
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

    /// MCP durations are strings; a number is refused like a string
    /// without a unit (60 is not silently 60 ms), except 0.
    #[test]
    fn mcp_durations() {
        use serde_json::json;
        assert_eq!(
            duration_value("timeout", &json!("2m")).expect("str"),
            Duration::from_secs(120)
        );
        assert_eq!(
            duration_value("timeout", &json!(0)).expect("zero"),
            Duration::ZERO
        );
        for number in [json!(60), json!(60.0), json!(1500)] {
            let err = duration_value("timeout", &number).expect_err("a number");
            assert!(err.message.starts_with("timeout: \""), "{}", err.message);
            assert!(
                err.message.contains("has no unit; write e.g."),
                "{}",
                err.message
            );
        }
        let err = duration_value("timeout", &json!(60)).expect_err("60");
        let string = duration_value("timeout", &json!("60")).expect_err("\"60\"");
        assert_eq!(err.message, string.message);
        assert!(err.message.contains("60s, 60ms or 60m"), "{}", err.message);
        for bad in [json!(-1), json!(1.5), json!(true), json!(null), json!([1])] {
            let err = duration_value("timeout", &bad).expect_err("not a duration");
            assert!(
                err.message.contains("expected a duration string"),
                "{bad}: {err}"
            );
        }
    }
}
