//! Embedded web dashboard (a single self-contained HTML file).
//!
//! The page is compiled in twice: as is, and gzip-compressed by `build.rs`,
//! which also derives its entity tags from a hash of its content. Clients that
//! accept gzip get the compressed copy. Every response carries a strong `ETag`
//! and `Cache-Control: no-cache`, so a reload revalidates and costs a 304.

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};

const INDEX_HTML: &str = include_str!("../../ui/index.html");
const INDEX_HTML_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/index.html.gz"));
/// Strong entity tag of the uncompressed page.
const ETAG: &str = include_str!(concat!(env!("OUT_DIR"), "/index.html.etag"));
/// Strong entity tag of the gzip representation (RFC 9110 §8.8.3: a content
/// coding makes a different representation, so it needs its own tag).
const ETAG_GZIP: &str = include_str!(concat!(env!("OUT_DIR"), "/index.html.gz.etag"));

const CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'";

pub async fn index(headers: HeaderMap) -> Response {
    let gzip = accepts_gzip(&headers);
    let etag = if gzip { ETAG_GZIP } else { ETAG };
    // Sent with 304 responses too (RFC 9110 §15.4.5).
    let common = [
        (header::ETAG, etag),
        (header::CACHE_CONTROL, "no-cache"),
        (header::VARY, "Accept-Encoding"),
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    if none_match_fails(&headers, etag) {
        return (StatusCode::NOT_MODIFIED, common).into_response();
    }
    let content_type = (header::CONTENT_TYPE, "text/html; charset=utf-8");
    if gzip {
        let parts = [content_type, (header::CONTENT_ENCODING, "gzip")];
        (common, parts, INDEX_HTML_GZ).into_response()
    } else {
        (common, [content_type], INDEX_HTML).into_response()
    }
}

/// Whether `If-None-Match` lists `etag` (weak comparison, RFC 9110 §13.1.2) or `*`.
fn none_match_fails(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

/// Whether `Accept-Encoding` allows gzip: listed (or covered by `*`) with a
/// non-zero quality value. No header means identity only.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let (mut gzip, mut any) = (None, None);
    let items = headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','));
    for item in items {
        let mut params = item.split(';');
        let coding = params.next().unwrap_or_default().trim();
        let q = params
            .filter_map(|p| {
                let (k, v) = p.split_once('=')?;
                k.trim().eq_ignore_ascii_case("q").then(|| v.trim())
            })
            .next()
            // A malformed weight disables the coding rather than guessing.
            .map_or(1.0, |v| v.parse::<f32>().unwrap_or(0.0));
        if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
            gzip = Some(q > 0.0);
        } else if coding == "*" {
            any = Some(q > 0.0);
        }
    }
    gzip.or(any).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    //! Checks of the dashboard: its colour tokens keep the WCAG AA contrast
    //! ratio (4.5:1) for text in both themes, it loads nothing from elsewhere,
    //! and its motion respects `prefers-reduced-motion`.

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
                ("body text on page".to_owned(), get("text"), get("bg")),
                // Table headers, hovered rows, code blocks, the navigation track.
                (
                    "muted text on surface-2".to_owned(),
                    get("muted"),
                    get("surface-2"),
                ),
                (
                    "body text on surface-2".to_owned(),
                    get("text"),
                    get("surface-2"),
                ),
                ("link text".to_owned(), get("accent"), surface),
                ("link text on page".to_owned(), get("accent"), get("bg")),
                // The selected status chip.
                (
                    "accent on accent-soft".to_owned(),
                    get("accent"),
                    get("accent-soft"),
                ),
            ]);
            // Status coloured text on the surface (error names, history event
            // types). Contrast is symmetric, so this also covers the step
            // stations, which draw the surface colour on a solid status colour.
            for s in STATUSES {
                pairs.push((
                    format!("{s} text on surface"),
                    get(&format!("{s}-f")),
                    surface,
                ));
            }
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
    fn page_loads_nothing_from_elsewhere() {
        // The CSP allows inline code, same-origin requests and data: images only.
        let html = INDEX_HTML.replace("http://www.w3.org/2000/svg", "");
        for needle in [
            "http://",
            "https://",
            "src=\"//",
            "href=\"//",
            "@import",
            "<script src",
            "rel=\"stylesheet",
        ] {
            assert!(!html.contains(needle), "external reference: {needle}");
        }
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
    fn motion_is_disabled_for_reduced_motion() {
        let start = INDEX_HTML
            .find("@media (prefers-reduced-motion: reduce)")
            .expect("reduced motion block");
        let block = &INDEX_HTML[start..];
        let block = &block[..block.find("\n}").expect("end of block")];
        assert!(block.contains("animation: none !important"), "{block}");
        assert!(block.contains("transition: none !important"), "{block}");
        // Script driven motion (particles, confetti, page transitions) follows the same preference.
        assert!(INDEX_HTML.contains("matchMedia('(prefers-reduced-motion: reduce)')"));
    }

    #[test]
    fn drawn_checks_are_visible_with_reduced_motion() {
        // A check drawn by animating `stroke-dashoffset` from 1 to 0 stays
        // invisible when reduced motion turns the animation off, unless that
        // block shows it at once.
        let reduced = &INDEX_HTML[INDEX_HTML
            .find("@media (prefers-reduced-motion: reduce)")
            .expect("reduced motion block")..];
        let reduced = &reduced[..reduced.find("\n}").expect("end of block")];
        let mut drawn = Vec::new();
        for line in INDEX_HTML.lines() {
            let Some((selector, body)) = line.split_once('{') else {
                continue;
            };
            if body.contains("stroke-dashoffset: 1;") && body.contains("forwards") {
                drawn.push(selector.trim());
            }
        }
        assert!(!drawn.is_empty(), "no drawn checks found");
        for selector in drawn {
            let shown = reduced.lines().any(|l| {
                l.contains("stroke-dashoffset: 0")
                    && l.split('{')
                        .next()
                        .unwrap()
                        .split(',')
                        .any(|s| s.trim() == selector)
            });
            assert!(shown, "{selector} stays hidden with reduced motion");
        }
    }

    /// The dashboard's API requests: method, path and literal query keys.
    fn dashboard_requests() -> Vec<(String, String, Vec<String>)> {
        // Paths held in constants (`const runUrl = `…`;`).
        let constant = |name: &str| {
            let at = INDEX_HTML
                .find(&format!("const {name} = `"))
                .unwrap_or_else(|| panic!("const {name} not found"));
            let rest = &INDEX_HTML[at + name.len() + 10..];
            rest[..rest.find('`').unwrap()].to_owned()
        };
        let mut out = Vec::new();
        for (i, _) in INDEX_HTML.match_indices("api('") {
            let call = &INDEX_HTML[i + 5..];
            let call = &call[..call.find('\n').unwrap()];
            let (method, rest) = call.split_once("', ").expect("api('METHOD', path");
            let path = if let Some(r) = rest.strip_prefix(['\'', '`']) {
                r[..r.find(['\'', '`']).unwrap()].to_owned()
            } else {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                constant(&name)
            };
            // `${runUrl}` and the like resolve to their constants.
            let mut path = path;
            for name in ["runUrl", "eventsUrl"] {
                if path.contains(&format!("${{{name}}}")) {
                    path = path.replace(&format!("${{{name}}}"), &constant(name));
                }
            }
            // Keys of a literal `{ query: { … } }` object (a function call is not followed).
            let mut keys = Vec::new();
            let args = &rest[rest.find([',', ')']).unwrap_or(0)..];
            if let Some(q) = args.split_once("query: {").map(|(_, q)| q) {
                let q = &q[..q.find('}').unwrap()];
                for entry in q.split(',') {
                    let key = entry.split(':').next().unwrap().trim();
                    if !key.is_empty() {
                        keys.push(key.to_owned());
                    }
                }
            }
            out.push((method.to_owned(), path, keys));
        }
        out
    }

    #[test]
    fn every_api_request_is_a_documented_operation() {
        let spec: serde_json::Value =
            serde_json::from_str(include_str!("../../openapi.json")).expect("openapi.json");
        let paths = spec["paths"].as_object().expect("paths");
        let requests = dashboard_requests();
        assert!(requests.len() > 15, "{requests:?}");
        for (method, path, keys) in &requests {
            let ui: Vec<&str> = path.split('/').collect();
            // `${…}` in the page matches any segment, `{param}` in the spec only `${…}`.
            let op = paths.iter().find_map(|(p, ops)| {
                let spec: Vec<&str> = p.split('/').collect();
                let same = spec.len() == ui.len()
                    && spec
                        .iter()
                        .zip(&ui)
                        .all(|(s, u)| u.starts_with("${") || (!s.starts_with('{') && s == u));
                if same {
                    ops.get(method.to_lowercase())
                } else {
                    None
                }
            });
            let op = op.unwrap_or_else(|| panic!("{method} {path} is not in openapi.json"));
            let params: Vec<&str> = op["parameters"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["in"] == "query")
                .filter_map(|p| p["name"].as_str())
                .collect();
            for key in keys {
                assert!(
                    params.contains(&key.as_str()),
                    "{method} {path}: unknown query parameter {key}"
                );
            }
        }
    }

    #[test]
    fn run_page_polls_the_cheap_reads() {
        // The run page re-reads the run without its payloads and only the
        // steps resolved since the last read (see `refreshAll`).
        let requests = dashboard_requests();
        let has = |path: &str, key: Option<&str>| {
            requests.iter().any(|(m, p, k)| {
                m == "GET" && p == path && key.is_none_or(|key| k.iter().any(|x| x == key))
            })
        };
        assert!(has("/v1/runs/${enc(id)}/summary", None), "{requests:?}");
        assert!(
            has("/v1/runs/${enc(id)}/steps", Some("after_seq")),
            "{requests:?}"
        );
    }

    #[test]
    fn solid_danger_button_uses_its_foreground_token() {
        assert!(INDEX_HTML.contains(
            ".btn.danger.solid { background: var(--danger); border-color: var(--danger); color: var(--danger-fg); }"
        ));
    }

    #[test]
    fn run_summary_shows_consecutive_lease_expiries() {
        let summary = &INDEX_HTML[INDEX_HTML
            .find("function renderSummary")
            .expect("run summary")..];
        let summary = &summary[..summary.find("\n  }\n").expect("end of renderSummary")];
        // Older servers do not send the field: `undefined > 0` is false.
        assert!(
            summary.contains("if (r.lease_expiries > 0)"),
            "the summary shows lease_expiries only when above 0"
        );
        assert!(
            summary
                .contains("add('Lease expiries', `${r.lease_expiries} in a row without progress`")
        );
    }

    #[test]
    fn paused_schedules_show_their_reason_as_text() {
        // `h()` appends strings as text nodes, and nothing parses markup.
        for sink in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(!INDEX_HTML.contains(sink), "{sink}");
        }
        let view = &INDEX_HTML[INDEX_HTML
            .find("function SchedulesView")
            .expect("schedules view")..];
        assert!(
            view.contains("s.paused && s.paused_reason && h('span', { class: 'sub ellipsis', title: s.paused_reason }, s.paused_reason)"),
            "the State column shows the pause reason"
        );
    }
}
