//! Embedded web dashboard (a single self-contained HTML file).

use axum::http::header;
use axum::response::IntoResponse;

const INDEX_HTML: &str = include_str!("../../ui/index.html");

pub async fn index() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        INDEX_HTML,
    )
}

#[cfg(test)]
mod tests {
    //! Checks of the dashboard's colour tokens: text must keep the WCAG AA
    //! contrast ratio (4.5:1) against its background in both themes.

    use super::INDEX_HTML;
    use std::collections::HashMap;

    const AA: f64 = 4.5;
    const STATUSES: [&str; 7] = [
        "pending",
        "running",
        "suspended",
        "completed",
        "failed",
        "cancelled",
        "retrying",
    ];

    /// The `--name: value;` custom properties declared in the CSS block starting at `selector`.
    fn tokens(selector: &str) -> HashMap<String, String> {
        let start = INDEX_HTML
            .find(selector)
            .unwrap_or_else(|| panic!("{selector} not found"));
        let body = &INDEX_HTML[start + selector.len()..];
        let body = &body[..body.find('}').expect("unterminated block")];
        body.split(';')
            .filter_map(|decl| {
                let (name, value) = decl.trim().split_once(':')?;
                let name = name.trim().strip_prefix("--")?;
                Some((name.to_owned(), value.trim().to_owned()))
            })
            .collect()
    }

    /// Light theme tokens, and dark theme tokens (light ones overridden by the dark block).
    fn themes() -> [(&'static str, HashMap<String, String>); 2] {
        let light = tokens(":root {");
        let mut dark = light.clone();
        dark.extend(tokens(":root[data-theme=dark] {"));
        [("light", light), ("dark", dark)]
    }

    /// Parses `#rgb`, `#rrggbb` or `rgb(r g b / a)` into RGBA (0-255, alpha 0-1).
    fn color(value: &str) -> [f64; 4] {
        if let Some(hex) = value.strip_prefix('#') {
            let hex: String = if hex.len() == 3 {
                hex.chars().flat_map(|c| [c, c]).collect()
            } else {
                hex.to_owned()
            };
            let channel = |i: usize| f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap());
            return [channel(0), channel(2), channel(4), 1.0];
        }
        let inner = value
            .strip_prefix("rgb(")
            .and_then(|v| v.strip_suffix(')'))
            .unwrap_or_else(|| panic!("unsupported colour {value}"));
        let (rgb, alpha) = inner.split_once('/').unwrap_or((inner, "1"));
        let c: Vec<f64> = rgb.split_whitespace().map(|n| n.parse().unwrap()).collect();
        [c[0], c[1], c[2], alpha.trim().parse().unwrap()]
    }

    /// `fg` composited over the opaque colour `bg`.
    fn over(fg: [f64; 4], bg: [f64; 4]) -> [f64; 4] {
        let mix = |i: usize| fg[i] * fg[3] + bg[i] * (1.0 - fg[3]);
        [mix(0), mix(1), mix(2), 1.0]
    }

    fn luminance(c: [f64; 4]) -> f64 {
        let lin = |v: f64| {
            let v = v / 255.0;
            if v <= 0.039_28 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
    }

    fn contrast(a: [f64; 4], b: [f64; 4]) -> f64 {
        let (x, y) = (luminance(a), luminance(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn text_colours_meet_wcag_aa_in_both_themes() {
        let mut failures = Vec::new();
        for (theme, t) in themes() {
            let get = |name: &str| {
                color(
                    t.get(name)
                        .unwrap_or_else(|| panic!("--{name} missing in {theme}")),
                )
            };
            let surface = get("surface");
            let mut pairs: Vec<(String, [f64; 4], [f64; 4])> = STATUSES
                .iter()
                .map(|s| {
                    (
                        format!("{s} badge"),
                        get(&format!("{s}-f")),
                        over(get(&format!("{s}-b")), surface),
                    )
                })
                .collect();
            pairs.extend([
                (
                    "solid danger button".to_owned(),
                    get("danger-fg"),
                    get("danger"),
                ),
                ("primary button".to_owned(), get("accent-fg"), get("accent")),
                ("danger text".to_owned(), get("danger"), surface),
                ("muted text".to_owned(), get("muted"), surface),
                ("muted text on page".to_owned(), get("muted"), get("bg")),
                ("body text".to_owned(), get("text"), surface),
            ]);
            for (what, fg, bg) in pairs {
                let ratio = contrast(fg, bg);
                if ratio < AA {
                    failures.push(format!("{theme} {what}: {ratio:.2}:1"));
                }
            }
        }
        assert!(failures.is_empty(), "below WCAG AA contrast: {failures:?}");
    }

    #[test]
    fn uri_decoding_cannot_throw_out_of_the_router() {
        // `decodeURIComponent` throws on a malformed escape such as
        // `#/runs/abc%zz` (a hand-edited or truncated link); unguarded, that
        // leaves the page blank.
        for (i, _) in INDEX_HTML.match_indices("decodeURIComponent(") {
            let start = INDEX_HTML[..i].rfind('\n').map_or(0, |n| n + 1);
            let end = INDEX_HTML[i..]
                .find('\n')
                .map_or(INDEX_HTML.len(), |n| i + n);
            let line = &INDEX_HTML[start..end];
            assert!(
                line.contains("try {"),
                "decodeURIComponent outside try: {}",
                line.trim()
            );
        }
    }

    #[test]
    fn solid_danger_button_uses_its_foreground_token() {
        assert!(INDEX_HTML.contains(
            ".btn.danger.solid { background: var(--danger); border-color: var(--danger); color: var(--danger-fg); }"
        ));
    }
}
