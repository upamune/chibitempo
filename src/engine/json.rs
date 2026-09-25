//! Small helpers to produce JSON text without building `serde_json::Value`
//! trees (used for history event details).

use std::fmt::Write as _;

use chrono::{DateTime, SecondsFormat};

/// Formats epoch milliseconds as an RFC 3339 UTC timestamp with millisecond
/// precision (the wire format of every timestamp in the API).
pub(crate) fn rfc3339(ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(ms).map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// Incrementally writes a JSON object. Keys are trusted identifiers; string
/// values are escaped.
pub(crate) struct JsonObject {
    buf: String,
}

impl JsonObject {
    pub(crate) fn new() -> Self {
        let mut buf = String::with_capacity(64);
        buf.push('{');
        JsonObject { buf }
    }

    fn key(&mut self, key: &str) {
        if self.buf.len() > 1 {
            self.buf.push(',');
        }
        self.buf.push('"');
        self.buf.push_str(key);
        self.buf.push_str("\":");
    }

    /// Adds a string member.
    pub(crate) fn str(mut self, key: &str, value: &str) -> Self {
        self.key(key);
        write_string(&mut self.buf, value);
        self
    }

    /// Adds a string member, `null` when absent.
    pub(crate) fn opt_str(self, key: &str, value: Option<&str>) -> Self {
        match value {
            Some(v) => self.str(key, v),
            None => self.raw(key, "null"),
        }
    }

    /// Adds an integer member.
    pub(crate) fn int(mut self, key: &str, value: i64) -> Self {
        self.key(key);
        let _ = write!(self.buf, "{value}");
        self
    }

    /// Adds a timestamp member (RFC 3339), `null` when absent.
    pub(crate) fn time(self, key: &str, ms: Option<i64>) -> Self {
        match ms.and_then(rfc3339) {
            Some(t) => self.str(key, &t),
            None => self.raw(key, "null"),
        }
    }

    /// Adds a member whose value is already valid JSON text.
    pub(crate) fn raw(mut self, key: &str, json: &str) -> Self {
        self.key(key);
        self.buf.push_str(json);
        self
    }

    /// Returns the finished object.
    pub(crate) fn finish(mut self) -> String {
        self.buf.push('}');
        self.buf
    }
}

/// Appends `s` as a JSON string literal.
fn write_string(out: &mut String, s: &str) {
    out.reserve(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_json() {
        let json = JsonObject::new()
            .str("s", "a\"b\\c\n\u{1}é")
            .opt_str("none", None)
            .int("n", -42)
            .time("t", Some(0))
            .time("t2", None)
            .raw("r", "[1,2]")
            .finish();
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(v["s"], "a\"b\\c\n\u{1}é");
        assert!(v["none"].is_null());
        assert_eq!(v["n"], -42);
        assert_eq!(v["t"], "1970-01-01T00:00:00.000Z");
        assert!(v["t2"].is_null());
        assert_eq!(v["r"][1], 2);
        assert_eq!(JsonObject::new().finish(), "{}");
    }
}
