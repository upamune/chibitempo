//! Output of the command line client.
//!
//! * `json`: the API's JSON (or a documented wrapper), pretty-printed.
//! * `jsonl`: lists and streams one compact JSON value per line; anything
//!   else one compact JSON document.
//! * `text`: aligned tables and key/value cards for people, with relative
//!   times and dashboard links.
//! * `none`: nothing on stdout (the exit code tells the result).
//!
//! Errors always go to stderr: `{"error": {...}}` in the JSON formats, one
//! line of text otherwise.
//!
//! Strings from the server (worker ids, error messages, anything a worker
//! or its users chose) have their control characters escaped before text
//! output ([`sanitize`], [`text`], [`error_text`], [`compact`],
//! [`payload`]): an escape sequence could otherwise rewrite the terminal.
//!
//! Writing never panics: a reader that went away (`| head`) ends the command
//! quietly with exit 0, other write errors with exit 6.

use std::borrow::Cow;
use std::io::{IsTerminal as _, Write as _};

use chrono::{DateTime, Local, SecondsFormat, Utc};
use clap::ValueEnum;
use serde_json::Value;

use super::error::{CliError, Exit, truncate};

/// `--output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputArg {
    /// text on a terminal, json otherwise
    Auto,
    /// tables and cards for people
    Text,
    /// the API's JSON, pretty-printed
    Json,
    /// one compact JSON value per line (list items, stream events)
    Jsonl,
    /// no output; use the exit code
    None,
}

/// `--time-format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TimeFormat {
    /// "5m ago", "in 2h" (histories: time since the run was created)
    Relative,
    /// RFC 3339 in the local time zone
    Iso,
    /// exactly as the API returns it (RFC 3339 UTC with milliseconds)
    Raw,
}

/// `--color`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ColorArg {
    /// on a terminal, unless NO_COLOR is set
    Auto,
    Always,
    Never,
}

/// The effective output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
    Jsonl,
    None,
}

/// Resolves `auto` against whether stdout is a terminal.
pub fn resolve_format(arg: OutputArg, stdout_is_terminal: bool) -> Format {
    match arg {
        OutputArg::Auto if stdout_is_terminal => Format::Text,
        OutputArg::Auto | OutputArg::Json => Format::Json,
        OutputArg::Text => Format::Text,
        OutputArg::Jsonl => Format::Jsonl,
        OutputArg::None => Format::None,
    }
}

/// Resolves `--color` for a stream (NO_COLOR: <https://no-color.org>).
pub fn resolve_color(arg: ColorArg, is_terminal: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    match arg {
        ColorArg::Always => true,
        ColorArg::Never => false,
        ColorArg::Auto => is_terminal && no_color.is_none_or(|v| v.is_empty()),
    }
}

/// Where and how a command prints.
#[derive(Debug, Clone)]
pub struct Out {
    pub format: Format,
    pub time: TimeFormat,
    /// Color on stdout.
    pub color: bool,
    /// Color on stderr.
    pub err_color: bool,
    /// Stdout is a terminal (live redraws).
    pub tty: bool,
    pub now: DateTime<Utc>,
}

impl Out {
    pub fn new(output: OutputArg, time: TimeFormat, color: ColorArg) -> Out {
        let tty = std::io::stdout().is_terminal();
        let no_color = std::env::var_os("NO_COLOR");
        Out {
            format: resolve_format(output, tty),
            time,
            color: resolve_color(color, tty, no_color.as_deref()),
            err_color: resolve_color(color, std::io::stderr().is_terminal(), no_color.as_deref()),
            tty,
            now: Utc::now(),
        }
    }

    /// Plain output for tests.
    pub fn plain(format: Format) -> Out {
        Out {
            format,
            time: TimeFormat::Relative,
            color: false,
            err_color: false,
            tty: false,
            now: Utc::now(),
        }
    }

    pub fn is_text(&self) -> bool {
        self.format == Format::Text
    }

    pub fn is_json(&self) -> bool {
        matches!(self.format, Format::Json | Format::Jsonl)
    }

    /// Writes `s` and a newline to stdout, whatever the format (see
    /// [`write_stdout`]).
    pub fn println(&self, s: impl AsRef<str>) {
        let s = s.as_ref();
        let mut line = String::with_capacity(s.len() + 1);
        line.push_str(s);
        line.push('\n');
        write_stdout(&line, self.is_json());
    }

    /// Writes `s` to stdout as it is, whatever the format.
    pub fn print(&self, s: &str) {
        write_stdout(s, self.is_json());
    }

    /// Prints a JSON document (json: pretty, jsonl: one line).
    pub fn doc(&self, v: &Value) {
        match self.format {
            Format::Json => {
                self.println(serde_json::to_string_pretty(v).expect("serialize JSON"));
            }
            Format::Jsonl => self.println(serde_json::to_string(v).expect("serialize JSON")),
            Format::Text | Format::None => {}
        }
    }

    /// Prints a list: jsonl one item per line, json the whole `doc`.
    pub fn list(&self, doc: &Value, items: &[Value]) {
        match self.format {
            Format::Jsonl => {
                for item in items {
                    self.doc(item);
                }
            }
            _ => self.doc(doc),
        }
    }

    /// Prints a line of text output.
    pub fn line(&self, s: impl AsRef<str>) {
        if self.is_text() {
            self.println(s);
        }
    }

    /// Flushes stdout (for streams).
    pub fn flush(&self) {
        if let Err(e) = std::io::stdout().flush() {
            stdout_failed(e, self.is_json());
        }
    }

    /// An informational note on stderr (not in `none` mode).
    pub fn note(&self, s: impl AsRef<str>) {
        if self.format != Format::None {
            let text = sanitize(s.as_ref(), true);
            if self.err_color {
                write_stderr(&format!("\x1b[2m{text}\x1b[0m"));
            } else {
                write_stderr(&text);
            }
        }
    }

    /// A value for a machine on stderr (not in `none` mode): one compact
    /// JSON line, e.g. `{"next_cursor": ...}` after a `jsonl` list.
    pub fn note_json(&self, v: &Value) {
        if self.format != Format::None {
            write_stderr(&serde_json::to_string(v).expect("serialize JSON"));
        }
    }

    /// Prints an error to stderr; in text mode its `hint`, if any, on a
    /// second line.
    pub fn error(&self, e: &CliError) {
        if self.is_json() {
            write_stderr(&serde_json::to_string(&e.to_json()).expect("serialize JSON"));
            return;
        }
        let raw = e.to_text();
        let text = sanitize(&raw, true);
        if self.err_color {
            write_stderr(&format!("\x1b[1;31merror:\x1b[0m {text}"));
        } else {
            write_stderr(&format!("error: {text}"));
        }
        if let Some(hint) = e.details.get("hint").and_then(Value::as_str) {
            write_stderr(&format!("hint: {}", sanitize(hint, true)));
        }
    }

    fn paint(&self, code: &str, s: &str) -> String {
        if self.color && !s.is_empty() {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_owned()
        }
    }

    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }

    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }

    pub fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }

    pub fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }

    pub fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }

    /// A run, step or schedule status, colored by meaning.
    pub fn status(&self, s: &str) -> String {
        let code = match s {
            "completed" | "ok" | "active" => "32",
            "failed" | "timed_out" | "error" => "31",
            "cancelled" | "retrying" | "paused" => "33",
            "running" => "36",
            "suspended" | "waiting" => "35",
            "pending" => "34",
            _ => "",
        };
        if code.is_empty() {
            s.to_owned()
        } else {
            self.paint(code, s)
        }
    }

    /// A timestamp field (`null` → `-`) as `--time-format` asks (`iso`
    /// keeps the milliseconds, which order events within a second).
    pub fn time(&self, v: &Value) -> String {
        let Some(s) = v.as_str() else {
            return "-".to_owned();
        };
        let parsed = DateTime::parse_from_rfc3339(s);
        match (self.time, parsed) {
            (TimeFormat::Iso, Ok(t)) => t
                .with_timezone(&Local)
                .to_rfc3339_opts(SecondsFormat::Millis, true),
            (TimeFormat::Relative, Ok(t)) => relative(t.with_timezone(&Utc), self.now),
            _ => sanitize(s, false).into_owned(),
        }
    }

    /// A timestamp in a history: relative mode shows the time since `origin`.
    pub fn event_time(&self, v: &Value, origin: Option<DateTime<Utc>>) -> String {
        match (
            self.time,
            v.as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok()),
            origin,
        ) {
            (TimeFormat::Relative, Some(t), Some(o)) => {
                let ms = (t.with_timezone(&Utc) - o).num_milliseconds().max(0);
                format!("+{}.{:03}s", ms / 1000, ms % 1000)
            }
            _ => self.time(v),
        }
    }

    /// Prints rows as an aligned table under `headers`.
    pub fn table(&self, headers: &[&str], rows: &[Vec<String>]) {
        if !self.is_text() {
            return;
        }
        let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
        for row in rows {
            for (i, cell) in row.iter().enumerate() {
                if i < widths.len() {
                    widths[i] = widths[i].max(visible_len(cell));
                }
            }
        }
        let render = |cells: Vec<String>| -> String {
            let last = cells.len().saturating_sub(1);
            let mut line = String::new();
            for (i, cell) in cells.into_iter().enumerate() {
                let pad = if i == last {
                    0
                } else {
                    widths[i].saturating_sub(visible_len(&cell)) + 2
                };
                line.push_str(&cell);
                line.push_str(&" ".repeat(pad));
            }
            line.trim_end().to_owned()
        };
        self.println(render(headers.iter().map(|h| self.bold(h)).collect()));
        for row in rows {
            self.println(render(row.clone()));
        }
    }

    /// Prints `label  value` lines with aligned values.
    pub fn card(&self, rows: &[(&str, String)]) {
        if !self.is_text() {
            return;
        }
        let width = rows
            .iter()
            .map(|(l, _)| l.chars().count())
            .max()
            .unwrap_or(0);
        for (label, value) in rows {
            let pad = " ".repeat(width - label.chars().count() + 2);
            let mut lines = value.lines();
            let first = lines.next().unwrap_or_default();
            self.println(format!("{}{pad}{first}", self.bold(label)));
            for more in lines {
                self.println(format!("{}{more}", " ".repeat(width + 2)));
            }
        }
    }
}

/// Writes to stdout without panicking: a reader that went away (EPIPE, as
/// in `chibitempo run list | head -1`) ends the command quietly with exit 0;
/// another failure (a full disk) with an error on stderr and exit 6.
pub fn write_stdout(s: &str, json_errors: bool) {
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(s.as_bytes()) {
        drop(out);
        stdout_failed(e, json_errors);
    }
}

fn stdout_failed(e: std::io::Error, json_errors: bool) -> ! {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    let err = CliError::transport("io", format!("writing to standard output: {e}"));
    if json_errors {
        write_stderr(&serde_json::to_string(&err.to_json()).expect("serialize JSON"));
    } else {
        write_stderr(&format!("error: {}", err.to_text()));
    }
    std::process::exit(i32::from(Exit::Server.code()));
}

/// Writes a line to stderr, ignoring failures (there is nowhere left to
/// report them).
pub fn write_stderr(line: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(line.as_bytes());
    let _ = err.write_all(b"\n");
}

/// Escapes control characters (C0, DEL, C1) in a string from the server as
/// `\u{1b}`, so that it cannot move the cursor, recolor or retitle the
/// terminal; with `multiline`, newlines and tabs stay.
pub fn sanitize(s: &str, multiline: bool) -> Cow<'_, str> {
    let bad = |c: char| c.is_control() && !(multiline && matches!(c, '\n' | '\t'));
    if !s.chars().any(bad) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        if bad(c) {
            out.push_str(&format!("\\u{{{:x}}}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// JSON text from serde_json with DEL and C1 characters escaped too
/// (serde_json escapes only C0); the JSON means the same.
pub fn json_text(s: String) -> String {
    let bad = |c: char| c == '\u{7f}' || ('\u{80}'..='\u{9f}').contains(&c);
    if !s.chars().any(bad) {
        return s;
    }
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        if bad(c) {
            out.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
}

/// Re-indents valid JSON text without parsing its values, so that numbers
/// come out exactly as the server wrote them: `pretty` like serde_json's
/// pretty printer (two spaces), else compact (no insignificant whitespace).
pub fn reindent(raw: &str, pretty: bool) -> String {
    let mut out = String::with_capacity(raw.len() + raw.len() / 4);
    let mut depth = 0usize;
    let newline = |out: &mut String, depth: usize| {
        if pretty {
            out.push('\n');
            for _ in 0..depth {
                out.push_str("  ");
            }
        }
    };
    let mut chars = raw.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => {
                let mut end = raw.len();
                let mut escaped = false;
                for (j, d) in chars.by_ref() {
                    if escaped {
                        escaped = false;
                    } else if d == '\\' {
                        escaped = true;
                    } else if d == '"' {
                        end = j + 1;
                        break;
                    }
                }
                out.push_str(&raw[i..end]);
            }
            '{' | '[' => {
                while chars.next_if(|(_, d)| d.is_ascii_whitespace()).is_some() {}
                out.push(c);
                if chars.next_if(|(_, d)| matches!(d, '}' | ']')).is_some() {
                    out.push(if c == '{' { '}' } else { ']' });
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(',');
                newline(&mut out, depth);
            }
            ':' => {
                out.push(':');
                if pretty {
                    out.push(' ');
                }
            }
            c if c.is_ascii_whitespace() => {}
            c => out.push(c),
        }
    }
    out
}

/// Visible width of a string with ANSI color codes.
pub fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut in_escape = false;
    for c in s.chars() {
        if in_escape {
            if c == 'm' {
                in_escape = false;
            }
        } else if c == '\x1b' {
            in_escape = true;
        } else {
            n += 1;
        }
    }
    n
}

/// "just now", "42s ago", "5m ago", "3h ago", "2d ago", "in 10m".
pub fn relative(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - t).num_seconds();
    if secs.abs() < 2 {
        return "just now".to_owned();
    }
    let n = secs.unsigned_abs();
    let amount = if n < 60 {
        format!("{n}s")
    } else if n < 3600 {
        format!("{}m", n / 60)
    } else if n < 2 * 86400 {
        format!("{}h", n / 3600)
    } else {
        format!("{}d", n / 86400)
    };
    if secs < 0 {
        format!("in {amount}")
    } else {
        format!("{amount} ago")
    }
}

/// A duration for people: "850ms", "12.3s", "4m 5s", "3h 2m", "2d 4h".
pub fn human_duration(ms: i64) -> String {
    let ms = ms.max(0);
    let s = ms / 1000;
    if ms < 1000 {
        format!("{ms}ms")
    } else if s < 60 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if s < 3600 {
        format!("{}m {}s", s / 60, s % 60)
    } else if s < 86400 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}d {}h", s / 86400, (s % 86400) / 3600)
    }
}

/// Milliseconds between two timestamp fields, if both are set.
pub fn span_ms(from: &Value, to: &Value) -> Option<i64> {
    let parse = |v: &Value| {
        v.as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
    };
    Some((parse(to)? - parse(from)?).num_milliseconds())
}

/// A JSON value on one line, cut to `max` characters.
pub fn compact(v: &Value, max: usize) -> String {
    truncate(
        &json_text(serde_json::to_string(v).expect("serialize JSON")),
        max,
    )
}

/// A JSON value for a card: compact when short, pretty otherwise.
pub fn payload(v: &Value) -> String {
    let line = json_text(serde_json::to_string(v).expect("serialize JSON"));
    if line.chars().count() <= 100 {
        line
    } else {
        pretty(v)
    }
}

/// A JSON value pretty-printed for text output.
pub fn pretty(v: &Value) -> String {
    json_text(serde_json::to_string_pretty(v).expect("serialize JSON"))
}

/// `name: message` of an `ErrorInfo` on one line, or `-`.
pub fn error_text(v: &Value) -> String {
    let text = match (
        v.get("name").and_then(Value::as_str),
        v.get("message").and_then(Value::as_str),
    ) {
        (Some(n), Some(m)) => format!("{n}: {m}"),
        (Some(n), None) => n.to_owned(),
        (None, Some(m)) => m.to_owned(),
        _ => "-".to_owned(),
    };
    sanitize(&text, false).into_owned()
}

/// A string field on one line, or `-`.
pub fn text<'a>(v: &'a Value, key: &str) -> Cow<'a, str> {
    sanitize(v.get(key).and_then(Value::as_str).unwrap_or("-"), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    #[test]
    fn formats_resolve() {
        assert_eq!(resolve_format(OutputArg::Auto, true), Format::Text);
        assert_eq!(resolve_format(OutputArg::Auto, false), Format::Json);
        assert_eq!(resolve_format(OutputArg::Text, false), Format::Text);
        assert_eq!(resolve_format(OutputArg::Jsonl, true), Format::Jsonl);
        assert_eq!(resolve_format(OutputArg::None, true), Format::None);
    }

    #[test]
    fn colors_follow_no_color_unless_forced() {
        use std::ffi::OsStr;
        assert!(resolve_color(ColorArg::Auto, true, None));
        assert!(!resolve_color(ColorArg::Auto, false, None));
        assert!(!resolve_color(ColorArg::Auto, true, Some(OsStr::new("1"))));
        assert!(resolve_color(ColorArg::Auto, true, Some(OsStr::new(""))));
        assert!(resolve_color(
            ColorArg::Always,
            false,
            Some(OsStr::new("1"))
        ));
        assert!(!resolve_color(ColorArg::Never, true, None));
    }

    #[test]
    fn relative_times() {
        let now = Utc.with_ymd_and_hms(2026, 9, 25, 12, 0, 0).unwrap();
        let ago = |s: i64| relative(now - chrono::Duration::seconds(s), now);
        assert_eq!(ago(1), "just now");
        assert_eq!(ago(42), "42s ago");
        assert_eq!(ago(5 * 60 + 3), "5m ago");
        assert_eq!(ago(3 * 3600), "3h ago");
        assert_eq!(ago(47 * 3600), "47h ago");
        assert_eq!(ago(3 * 86400), "3d ago");
        assert_eq!(ago(-600), "in 10m");
    }

    #[test]
    fn durations_for_people() {
        assert_eq!(human_duration(850), "850ms");
        assert_eq!(human_duration(12_345), "12.3s");
        assert_eq!(human_duration(245_000), "4m 5s");
        assert_eq!(human_duration(3 * 3_600_000 + 120_000), "3h 2m");
        assert_eq!(human_duration(2 * 86_400_000 + 4 * 3_600_000), "2d 4h");
        assert_eq!(
            span_ms(
                &Value::from("2026-09-25T12:00:00.000Z"),
                &Value::from("2026-09-25T12:00:01.500Z")
            ),
            Some(1500)
        );
        assert_eq!(
            span_ms(&Value::Null, &Value::from("2026-09-25T12:00:01.500Z")),
            None
        );
    }

    #[test]
    fn times_follow_the_time_format() {
        let mut out = Out::plain(Format::Text);
        out.now = Utc.with_ymd_and_hms(2026, 9, 25, 12, 0, 0).unwrap();
        let v = Value::from("2026-09-25T11:55:00.000Z");
        assert_eq!(out.time(&v), "5m ago");
        assert_eq!(out.time(&Value::Null), "-");
        out.time = TimeFormat::Raw;
        assert_eq!(out.time(&v), "2026-09-25T11:55:00.000Z");
        out.time = TimeFormat::Iso;
        let iso = out.time(&Value::from("2026-09-25T11:55:00.250Z"));
        let back = DateTime::parse_from_rfc3339(&iso).expect(&iso);
        assert_eq!(back.timestamp_subsec_millis(), 250, "{iso}");
        assert!(iso.contains(".250"), "milliseconds are kept: {iso}");
        assert_eq!(out.time(&Value::from("soon\x1b[2J")), "soon\\u{1b}[2J");
        out.time = TimeFormat::Relative;
        let origin = DateTime::parse_from_rfc3339("2026-09-25T11:54:58.750Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(out.event_time(&v, Some(origin)), "+1.250s");
    }

    #[test]
    fn widths_ignore_color_codes() {
        assert_eq!(visible_len("\x1b[32mcompleted\x1b[0m"), 9);
        assert_eq!(visible_len("日本"), 2);
        let mut out = Out::plain(Format::Text);
        out.color = true;
        assert_eq!(out.status("failed"), "\x1b[31mfailed\x1b[0m");
        assert_eq!(out.status("whatever"), "whatever");
        out.color = false;
        assert_eq!(out.status("failed"), "failed");
    }

    #[test]
    fn payloads_and_errors() {
        let v = serde_json::json!({"a": 1});
        assert_eq!(payload(&v), r#"{"a":1}"#);
        let long = serde_json::json!({"k": "x".repeat(200)});
        assert!(payload(&long).contains('\n'));
        assert_eq!(compact(&long, 10).chars().count(), 10);
        assert_eq!(
            error_text(&serde_json::json!({"name": "E", "message": "m"})),
            "E: m"
        );
        assert_eq!(error_text(&Value::Null), "-");
    }

    /// Escape sequences from the server reach no terminal: ESC, BEL, CR,
    /// DEL and C1 (U+009B is CSI) are shown escaped in text output.
    #[test]
    fn control_characters_from_the_server_are_escaped() {
        let evil = "evil\x1b]0;PWNED\x07\x1b[31mRED\r\u{7f}\u{9b}2J";
        assert_eq!(
            sanitize(evil, false),
            "evil\\u{1b}]0;PWNED\\u{7}\\u{1b}[31mRED\\u{d}\\u{7f}\\u{9b}2J"
        );
        assert!(matches!(sanitize("plain text", false), Cow::Borrowed(_)));
        assert_eq!(sanitize("a\nb\tc", true), "a\nb\tc");
        assert_eq!(sanitize("a\nb\tc", false), "a\\u{a}b\\u{9}c");
        let v = serde_json::json!({
            "worker_id": evil,
            "error": {"name": "Error", "message": "boom\x1b[2J\nline 2"},
        });
        for shown in [
            text(&v, "worker_id").into_owned(),
            error_text(&v["error"]),
            compact(&v, 500),
            payload(&v),
            pretty(&v),
        ] {
            assert!(
                !shown.chars().any(|c| c.is_control() && c != '\n'),
                "{shown:?}"
            );
        }
        // JSON stays JSON with the same meaning.
        let back: Value = serde_json::from_str(&compact(&v, 500)).expect("json");
        assert_eq!(back, v);
        let mut out = Out::plain(Format::Text);
        out.time = TimeFormat::Raw;
        assert_eq!(out.time(&Value::from("\u{9b}6n")), "\\u{9b}6n");
    }

    #[test]
    fn reindenting_keeps_numbers_verbatim() {
        let raw = r#" {"a" : [1, 2.50, 12345678901234567890123, 1e400],"s":"x, \"y\": [z]","e":{ },"f":[ ],"n":null,"o":{"k":true}} "#;
        let pretty = reindent(raw, true);
        let expected = "{\n  \"a\": [\n    1,\n    2.50,\n    12345678901234567890123,\n    1e400\n  ],\n  \"s\": \"x, \\\"y\\\": [z]\",\n  \"e\": {},\n  \"f\": [],\n  \"n\": null,\n  \"o\": {\n    \"k\": true\n  }\n}";
        assert_eq!(pretty, expected);
        assert_eq!(
            reindent(raw, false),
            r#"{"a":[1,2.50,12345678901234567890123,1e400],"s":"x, \"y\": [z]","e":{},"f":[],"n":null,"o":{"k":true}}"#
        );
        // The same layout as serde_json's pretty printer.
        let v = serde_json::json!({"a": [1, {"b": []}], "c": {}, "d": "é\\\""});
        let compact = serde_json::to_string(&v).unwrap();
        assert_eq!(
            reindent(&compact, true),
            serde_json::to_string_pretty(&v).unwrap()
        );
        assert_eq!(reindent("42", true), "42");
    }
}
