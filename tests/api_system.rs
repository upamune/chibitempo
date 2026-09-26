//! Conformance tests for authentication, system endpoints and HTTP plumbing
//! (DESIGN §4.6, §5).

mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};

use common::*;

fn raw(method: Method, uri: &str, auth: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(a) = auth {
        b = b.header(header::AUTHORIZATION, a);
    }
    b.body(Body::empty()).expect("request")
}

#[tokio::test]
async fn auth_token_is_enforced_on_the_api_and_metrics() {
    let app = TestApp::build(AppOptions {
        auth_token: Some("s3cret".to_owned()),
        ..AppOptions::default()
    })
    .await;

    for uri in [
        "/v1/runs",
        "/v1/schedules",
        "/v1/workers",
        "/v1/stats",
        "/metrics",
        "/v1/runs/0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
    ] {
        for auth in [
            None,
            Some("Bearer wrong"),
            Some("Bearer s3cret2"),
            Some("Basic s3cret"),
            Some("s3cret"),
            Some("Bearer "),
        ] {
            let r = app.send(raw(Method::GET, uri, auth)).await;
            r.assert_problem(StatusCode::UNAUTHORIZED, "unauthorized");
        }
        let r = app.send(raw(Method::GET, uri, Some("Bearer s3cret"))).await;
        assert!(
            r.status == StatusCode::OK || r.status == StatusCode::NOT_FOUND,
            "{uri}: {}",
            r.status
        );
        // The scheme is case-insensitive (RFC 9110 §11.1).
        for auth in [
            "bearer s3cret",
            "BEARER s3cret",
            "Bearer  s3cret",
            " Bearer s3cret ",
        ] {
            let r = app.send(raw(Method::GET, uri, Some(auth))).await;
            assert!(
                r.status == StatusCode::OK || r.status == StatusCode::NOT_FOUND,
                "{uri} with {auth:?}: {}",
                r.status
            );
        }
    }
    // Every 401 carries the challenge (RFC 9110 §15.5.2).
    let r = app.send(raw(Method::GET, "/v1/runs", None)).await;
    assert_eq!(
        r.headers
            .get(header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer realm=\"chibitempo\"")
    );
    // Mutations too, before the body is even looked at.
    let req = Request::post("/v1/runs")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"workflow":"w"}"#))
        .expect("request");
    app.send(req)
        .await
        .assert_problem(StatusCode::UNAUTHORIZED, "unauthorized");
    let req = Request::post("/v1/runs")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("garbage"))
        .expect("request");
    app.send(req)
        .await
        .assert_problem(StatusCode::UNAUTHORIZED, "unauthorized");
    // The authenticated helper works.
    app.start_simple("w").await;

    // Probes and the OpenAPI document stay public.
    for uri in ["/healthz", "/readyz", "/openapi.json", "/docs", "/"] {
        let r = app.send(raw(Method::GET, uri, None)).await;
        r.assert_status(StatusCode::OK);
    }
}

#[tokio::test]
async fn no_auth_token_means_open_access() {
    let app = TestApp::new().await;
    let r = app.send(raw(Method::GET, "/v1/runs", None)).await;
    r.assert_status(StatusCode::OK);
    // A token sent anyway is ignored.
    let r = app
        .send(raw(Method::GET, "/v1/runs", Some("Bearer whatever")))
        .await;
    r.assert_status(StatusCode::OK);
}

#[tokio::test]
async fn probes() {
    let app = TestApp::new().await;
    let r = app.get("/healthz").await;
    r.assert_status(StatusCode::OK);
    assert_eq!(r.text(), "ok");
    let r = app.get("/readyz").await;
    r.assert_status(StatusCode::OK);
    assert_eq!(r.text(), "ok");
}

#[tokio::test]
async fn openapi_document_is_served_and_matches_the_checked_in_file() {
    let app = TestApp::new().await;
    let r = app.get("/openapi.json").await;
    r.assert_status(StatusCode::OK);
    assert!(r.content_type().starts_with("application/json"));
    let served = r.json();
    assert!(
        served["openapi"]
            .as_str()
            .is_some_and(|v| v.starts_with("3.1"))
    );
    let file = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/openapi.json"))
        .expect("read openapi.json");
    let file: Value = serde_json::from_str(&file).expect("parse openapi.json");
    assert_eq!(
        served, file,
        "openapi.json is stale: run `cargo run -- openapi -o openapi.json`"
    );
    // Every operation has a unique operationId (needed by SDK generators).
    let mut ids = std::collections::HashSet::new();
    for (_, item) in served["paths"].as_object().expect("paths") {
        for (_, op) in item.as_object().expect("path item") {
            let id = op["operationId"].as_str().expect("operationId");
            assert!(ids.insert(id.to_owned()), "duplicate operationId {id}");
        }
    }
    assert_eq!(ids.len(), 33);
    // Errors every operation can produce are documented on every operation,
    // so generated clients have types for them.
    for (path, item) in served["paths"].as_object().expect("paths") {
        for (method, op) in item.as_object().expect("path item") {
            let responses = op["responses"].as_object().expect("responses");
            let id = op["operationId"].as_str().expect("id");
            for status in ["401", "403", "500", "503"] {
                assert!(responses.contains_key(status), "{method} {path}: {status}");
            }
            if op.get("requestBody").is_some() {
                for status in ["400", "413"] {
                    assert!(responses.contains_key(status), "{id}: {status}");
                }
            }
            if op.get("parameters").is_some() {
                assert!(responses.contains_key("400"), "{id}: 400");
            }
        }
    }
    assert!(
        served["paths"]["/v1/runs"]["post"]["responses"]
            .get("409")
            .is_some(),
        "startRun documents the idempotency conflict"
    );

    let docs = app.get("/docs").await;
    docs.assert_status(StatusCode::OK);
    assert!(docs.content_type().starts_with("text/html"));
    assert!(docs.text().contains("/openapi.json"));
}

#[tokio::test]
async fn ui_can_be_disabled() {
    let app = TestApp::new().await;
    let r = app.get("/").await;
    r.assert_status(StatusCode::OK);
    assert!(r.content_type().starts_with("text/html"));
    assert!(r.headers.contains_key(header::CONTENT_SECURITY_POLICY));
    app.get("/ui").await.assert_status(StatusCode::OK);

    let app = TestApp::build(AppOptions {
        enable_ui: false,
        ..AppOptions::default()
    })
    .await;
    app.get("/")
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
    app.get("/ui")
        .await
        .assert_problem(StatusCode::NOT_FOUND, "not_found");
}

/// CRC-32 (IEEE 802.3), to check a gzip trailer against the uncompressed data.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn header(r: &Resp, name: header::HeaderName) -> &str {
    r.headers
        .get(&name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_else(|| panic!("{name} header missing"))
}

#[tokio::test]
async fn ui_is_served_gzip_compressed_with_strong_etags() {
    let app = TestApp::new().await;
    let get = |uri: &str, headers: &[(&str, &str)]| browser(Method::GET, uri, headers, "");

    // No Accept-Encoding: the page as is.
    let plain = app.send(get("/", &[])).await;
    plain.assert_status(StatusCode::OK);
    assert!(plain.headers.get(header::CONTENT_ENCODING).is_none());
    assert!(plain.body.starts_with(b"<!doctype html>"));
    let etag = header(&plain, header::ETAG).to_owned();
    assert!(
        etag.len() > 2 && etag.starts_with('"') && etag.ends_with('"'),
        "a strong entity tag: {etag}"
    );
    assert_eq!(header(&plain, header::CACHE_CONTROL), "no-cache");
    assert_eq!(header(&plain, header::VARY), "Accept-Encoding");
    assert_eq!(header(&plain, header::X_CONTENT_TYPE_OPTIONS), "nosniff");
    assert!(header(&plain, header::CONTENT_SECURITY_POLICY).contains("connect-src 'self'"));
    assert!(header(&plain, header::CONTENT_TYPE).starts_with("text/html"));

    // Accepting gzip: the pre-compressed copy, with its own tag.
    let gz = app
        .send(get("/", &[("accept-encoding", "gzip, deflate, br")]))
        .await;
    gz.assert_status(StatusCode::OK);
    assert_eq!(header(&gz, header::CONTENT_ENCODING), "gzip");
    assert!(header(&gz, header::CONTENT_TYPE).starts_with("text/html"));
    assert_eq!(header(&gz, header::VARY), "Accept-Encoding");
    assert!(gz.headers.contains_key(header::CONTENT_SECURITY_POLICY));
    let gz_etag = header(&gz, header::ETAG).to_owned();
    assert!(gz_etag.starts_with('"') && gz_etag != etag, "{gz_etag}");
    let (body, html) = (&gz.body, &plain.body);
    assert_eq!(&body[..3], &[0x1f, 0x8b, 8], "gzip member, deflate");
    assert!(
        body.len() * 2 < html.len(),
        "{} vs {}",
        body.len(),
        html.len()
    );
    // The gzip trailer: CRC-32 and length of the uncompressed page.
    let n = body.len();
    let crc = u32::from_le_bytes(body[n - 8..n - 4].try_into().expect("4 bytes"));
    let size = u32::from_le_bytes(body[n - 4..].try_into().expect("4 bytes"));
    assert_eq!(size as usize, html.len());
    assert_eq!(crc, crc32(html));
    // `/ui` is the same page.
    let ui = app.send(get("/ui", &[("accept-encoding", "gzip")])).await;
    assert_eq!(header(&ui, header::ETAG), gz_etag);
    assert_eq!(&ui.body, body);

    // Content negotiation.
    for (accept, gzip) in [
        ("gzip", true),
        ("GZIP;q=0.5", true),
        ("x-gzip", true),
        ("*", true),
        ("br;q=1, *;q=0.1", true),
        ("gzip;q=0", false),
        ("gzip;q=0.000, *", false),
        ("*;q=0", false),
        ("identity", false),
        ("br, deflate", false),
        ("gzip;q=oops", false),
    ] {
        let r = app.send(get("/", &[("accept-encoding", accept)])).await;
        r.assert_status(StatusCode::OK);
        assert_eq!(
            r.headers.get(header::CONTENT_ENCODING).is_some(),
            gzip,
            "Accept-Encoding: {accept}"
        );
        assert_eq!(
            header(&r, header::ETAG),
            if gzip {
                gz_etag.as_str()
            } else {
                etag.as_str()
            },
            "{accept}"
        );
    }

    // Revalidation: a matching If-None-Match gets 304 without a body.
    let weak_gz = format!("W/{gz_etag}");
    let listed = format!("\"other\", {etag}");
    for (accept, inm, tag) in [
        ("gzip", gz_etag.as_str(), &gz_etag),
        ("", etag.as_str(), &etag),
        ("gzip", weak_gz.as_str(), &gz_etag),
        ("", listed.as_str(), &etag),
        ("gzip", "*", &gz_etag),
    ] {
        let mut h = vec![("if-none-match", inm)];
        if !accept.is_empty() {
            h.push(("accept-encoding", accept));
        }
        let r = app.send(get("/", &h)).await;
        r.assert_status(StatusCode::NOT_MODIFIED);
        assert!(r.body.is_empty(), "{inm}");
        assert_eq!(header(&r, header::ETAG), tag.as_str());
        assert_eq!(header(&r, header::CACHE_CONTROL), "no-cache");
        assert_eq!(header(&r, header::VARY), "Accept-Encoding");
        assert!(r.headers.get(header::CONTENT_ENCODING).is_none());
    }
    // A tag of another version, or of the other representation, gets the page.
    for (accept, inm) in [
        ("gzip", "\"0123\""),
        ("gzip", etag.as_str()),
        ("", gz_etag.as_str()),
    ] {
        let mut h = vec![("if-none-match", inm)];
        if !accept.is_empty() {
            h.push(("accept-encoding", accept));
        }
        let r = app.send(get("/", &h)).await;
        r.assert_status(StatusCode::OK);
        assert!(!r.body.is_empty());
    }

    // HEAD: the headers of GET, no body.
    let head = app
        .send(browser(
            Method::HEAD,
            "/",
            &[("accept-encoding", "gzip")],
            "",
        ))
        .await;
    head.assert_status(StatusCode::OK);
    assert_eq!(header(&head, header::CONTENT_ENCODING), "gzip");
    assert_eq!(header(&head, header::ETAG), gz_etag);
    assert!(head.body.is_empty());
}

#[tokio::test]
async fn unknown_routes_are_problem_json() {
    let app = TestApp::new().await;
    for uri in [
        "/nope",
        "/v1",
        "/v1/unknown",
        "/v2/runs",
        "/v1/runs/a/b/c/d",
    ] {
        app.get(uri)
            .await
            .assert_problem(StatusCode::NOT_FOUND, "not_found");
    }
    // A known path with the wrong method: a problem, with the allowed methods.
    let r = app.call(Method::PATCH, "/v1/runs", None).await;
    r.assert_problem(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    let allow = r
        .headers
        .get(header::ALLOW)
        .and_then(|v| v.to_str().ok())
        .expect("Allow header");
    assert!(allow.contains("GET") && allow.contains("POST"), "{allow}");
    app.call(Method::PUT, "/v1/runs/x/cancel", None)
        .await
        .assert_problem(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
}

/// A request as a browser would send it.
fn browser(method: Method, uri: &str, headers: &[(&str, &str)], body: &str) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::from(body.to_owned())).expect("request")
}

#[tokio::test]
async fn servers_without_a_token_refuse_cross_site_and_rebinding_requests() {
    let app = TestApp::build(AppOptions {
        allowed_hosts: vec!["jobs.lan".to_owned()],
        ..AppOptions::default()
    })
    .await;
    app.put(
        "/v1/schedules/nightly-backup",
        json!({ "cron": "@daily", "workflow": "backup" }),
    )
    .await
    .assert_status(StatusCode::CREATED);
    let id = app.start_simple("w").await;
    let host = ("host", "127.0.0.1:7777");

    // A page on another site: simple requests need no CORS preflight, so
    // without this check their side effects would happen.
    let evil = [
        host,
        ("origin", "https://evil.example"),
        ("sec-fetch-site", "cross-site"),
    ];
    for (method, uri, body) in [
        (Method::POST, "/v1/schedules/nightly-backup/trigger", ""),
        (Method::POST, "/v1/schedules/nightly-backup/pause", ""),
        (
            Method::POST,
            &*format!("/v1/runs/{id}/cancel"),
            r#"{"reason":"x"}"#,
        ),
    ] {
        let mut headers = evil.to_vec();
        headers.push(("content-type", "text/plain"));
        app.send(browser(method, uri, &headers, body))
            .await
            .assert_problem(StatusCode::FORBIDDEN, "forbidden");
    }
    // Browsers without Sec-Fetch-Site: the Origin decides.
    app.send(browser(
        Method::POST,
        "/v1/schedules/nightly-backup/trigger",
        &[host, ("origin", "http://localhost:3000")],
        "",
    ))
    .await
    .assert_problem(StatusCode::FORBIDDEN, "forbidden");
    assert_eq!(app.run(&id).await["status"], "pending");
    let s = app.get("/v1/schedules/nightly-backup").await.json();
    assert_eq!(s["paused"], false);
    assert_eq!(s["last_run_id"], Value::Null);

    // DNS rebinding: the attacker's name resolves to us, even reads are refused.
    app.send(browser(
        Method::GET,
        "/v1/runs",
        &[("host", "evil.example:7777")],
        "",
    ))
    .await
    .assert_problem(StatusCode::FORBIDDEN, "forbidden");

    // The dashboard itself, CLI clients and the SDK are unaffected.
    let same_origin = [
        host,
        ("origin", "http://127.0.0.1:7777"),
        ("sec-fetch-site", "same-origin"),
    ];
    app.send(browser(
        Method::POST,
        &format!("/v1/runs/{id}/cancel"),
        &same_origin,
        "",
    ))
    .await
    .assert_status(StatusCode::OK);
    for h in [
        "localhost:7777",
        "[::1]:7777",
        "10.1.2.3:7777",
        "jobs.lan:7777",
    ] {
        app.send(browser(Method::GET, "/v1/runs", &[("host", h)], ""))
            .await
            .assert_status(StatusCode::OK);
    }
    // Following a link to the dashboard from another site is a read.
    app.send(browser(Method::GET, "/", &evil, ""))
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn servers_with_a_token_rely_on_it_instead() {
    let app = TestApp::build(AppOptions {
        auth_token: Some("s3cret".to_owned()),
        ..AppOptions::default()
    })
    .await;
    // Any host name works (reverse proxies), and a cross-site request fails
    // for lack of the token, not because of where it comes from.
    let r = app
        .send(browser(
            Method::GET,
            "/v1/runs",
            &[
                ("host", "jobs.example.com"),
                ("authorization", "Bearer s3cret"),
            ],
            "",
        ))
        .await;
    r.assert_status(StatusCode::OK);
    app.send(browser(
        Method::POST,
        "/v1/runs",
        &[
            ("host", "jobs.example.com"),
            ("origin", "https://evil.example"),
        ],
        r#"{"workflow":"w"}"#,
    ))
    .await
    .assert_problem(StatusCode::UNAUTHORIZED, "unauthorized");
}

#[tokio::test]
async fn docs_pin_their_script_and_restrict_the_page() {
    let app = TestApp::new().await;
    let r = app.get("/docs").await;
    r.assert_status(StatusCode::OK);
    let html = r.text();
    assert!(
        html.contains("@scalar/api-reference@1.72.0/dist/browser/standalone.js"),
        "{html}"
    );
    assert!(html.contains(r#"integrity="sha384-"#), "{html}");
    assert!(html.contains(r#"crossorigin="anonymous""#), "{html}");
    let csp = r
        .headers
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .expect("CSP");
    assert!(csp.contains("connect-src 'self'"), "{csp}");
    assert!(csp.contains("default-src 'none'"), "{csp}");
    assert!(!csp.contains("unsafe-eval"), "{csp}");
}

#[tokio::test]
async fn request_bodies_over_the_limit_are_rejected() {
    let app = TestApp::build(AppOptions {
        max_body_bytes: 1024,
        ..AppOptions::default()
    })
    .await;
    let big = "x".repeat(2048);
    // With a Content-Length header (what real clients send).
    let r = app
        .post("/v1/runs", json!({ "workflow": "w", "input": big }))
        .await;
    r.assert_problem(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    // Without Content-Length (e.g. a chunked upload).
    let body = serde_json::to_vec(&json!({ "workflow": "w", "input": big })).expect("json");
    let req = Request::post("/v1/runs")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("request");
    app.send(req)
        .await
        .assert_problem(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    // Optional bodies (cancel) are limited too.
    let id = app.start_simple("w").await;
    let r = app
        .post(&format!("/v1/runs/{id}/cancel"), json!({ "reason": big }))
        .await;
    r.assert_problem(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    // Just under the limit is fine.
    let ok = "y".repeat(900);
    app.post("/v1/runs", json!({ "workflow": "w", "input": ok }))
        .await
        .assert_status(StatusCode::CREATED);
    assert_eq!(app.run(&id).await["status"], "pending");
    assert!(app.metrics.http_errors_4xx.get() >= 3);
}

#[tokio::test]
async fn stats_and_workers() {
    let app = TestApp::new().await;
    let a = app.start_simple("alpha").await;
    app.start_simple("alpha").await;
    let b = app.start_simple("beta").await;
    app.post_empty(&format!("/v1/runs/{b}/cancel"))
        .await
        .assert_status(StatusCode::OK);
    let t = app
        .poll_with(
            &["alpha"],
            json!({ "worker_id": "zz-worker", "queue": "default" }),
        )
        .await
        .pop()
        .expect("task");
    assert_eq!(task_run_id(&t), a);
    app.post(
        "/v1/worker/poll",
        json!({ "worker_id": "aa-worker", "queue": "other", "workflows": [{ "name": "x" }, { "name": "y" }], "wait_ms": 0 }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.post(
        "/v1/worker/heartbeat",
        json!({ "worker_id": "zz-worker", "leases": [{ "run_id": a, "lease_id": lease_of(&t) }, { "run_id": "x", "lease_id": "y" }] }),
    )
    .await
    .assert_status(StatusCode::OK);
    app.put(
        "/v1/schedules/s1",
        json!({ "cron": "@daily", "workflow": "alpha" }),
    )
    .await
    .assert_status(StatusCode::CREATED);

    let r = app.get("/v1/stats").await;
    r.assert_status(StatusCode::OK);
    let s = r.json();
    assert_eq!(s["version"], env!("CARGO_PKG_VERSION"));
    assert!(s["uptime_ms"].as_i64().is_some_and(|u| u >= 0));
    assert!((ms(&s["server_time"]) - now_ms()).abs() < 5_000);
    assert_eq!(
        s["runs"],
        json!({ "pending": 1, "running": 1, "suspended": 0, "completed": 0, "failed": 0, "cancelled": 1 })
    );
    let mut wfs = s["workflows"].as_array().expect("workflows").clone();
    wfs.sort_by_key(|w| w["workflow"].as_str().unwrap_or_default().to_owned());
    assert_eq!(
        wfs,
        vec![
            json!({ "workflow": "alpha", "counts": { "pending": 1, "running": 1, "suspended": 0, "completed": 0, "failed": 0, "cancelled": 0 } }),
            json!({ "workflow": "beta", "counts": { "pending": 0, "running": 0, "suspended": 0, "completed": 0, "failed": 0, "cancelled": 1 } }),
        ]
    );
    assert_eq!(s["schedules"], 1);
    assert_eq!(s["workers"], 2);

    let w = app.get("/v1/workers").await;
    w.assert_status(StatusCode::OK);
    let items = w.json()["items"].as_array().expect("items").clone();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["worker_id"], "aa-worker");
    assert_eq!(items[0]["queue"], "other");
    assert_eq!(items[0]["workflows"], json!(["x", "y"]));
    assert_eq!(items[0]["active_leases"], 0);
    assert_eq!(items[1]["worker_id"], "zz-worker");
    assert_eq!(items[1]["queue"], "default");
    assert_eq!(items[1]["workflows"], json!(["alpha"]));
    assert_eq!(items[1]["active_leases"], 2);
    assert!(ms(&items[1]["first_seen_at"]) <= ms(&items[1]["last_seen_at"]));
}

#[tokio::test]
async fn metrics_exposition() {
    let app = TestApp::new().await;
    let id = app.start_simple("w").await;
    let t = app.poll_one("w").await.expect("task");
    app.complete_step(&id, &lease_of(&t), "s", json!(1))
        .await
        .assert_status(StatusCode::OK);
    app.complete_run(&id, &lease_of(&t), json!(1))
        .await
        .assert_status(StatusCode::OK);
    app.start_simple("w").await;
    app.get("/v1/runs/missing").await; // a 4xx

    let r = app.get("/metrics").await;
    r.assert_status(StatusCode::OK);
    assert!(r.content_type().starts_with("text/plain"));
    let text = r.text();
    let value = |line_prefix: &str| -> f64 {
        text.lines()
            .find(|l| l.starts_with(line_prefix) && l[line_prefix.len()..].starts_with(' '))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("metric {line_prefix} missing in\n{text}"))
    };
    assert_eq!(value("chibitempo_runs_created_total"), 2.0);
    assert_eq!(value("chibitempo_runs_leased_total"), 1.0);
    assert_eq!(value("chibitempo_steps_completed_total"), 1.0);
    assert_eq!(
        value("chibitempo_runs_finished_total{status=\"completed\"}"),
        1.0
    );
    assert_eq!(value("chibitempo_runs{status=\"pending\"}"), 1.0);
    assert_eq!(value("chibitempo_runs{status=\"completed\"}"), 1.0);
    assert_eq!(value("chibitempo_runs{status=\"running\"}"), 0.0);
    assert_eq!(value("chibitempo_workers"), 1.0);
    assert_eq!(value("chibitempo_poll_waiters"), 0.0);
    assert!(value("chibitempo_db_size_bytes") > 0.0);
    assert!(value("chibitempo_disk_free_bytes") > 0.0);
    assert!(value("chibitempo_db_write_batches_total") >= 1.0);
    assert!(value("chibitempo_http_errors_total{class=\"4xx\"}") >= 1.0);
    assert!(value("chibitempo_http_requests_total") >= 6.0);
    // Every sample has HELP and TYPE lines.
    for line in text.lines().filter(|l| !l.starts_with('#')) {
        let name = line.split(['{', ' ']).next().expect("name");
        assert!(
            text.contains(&format!("# TYPE {name} ")),
            "no TYPE for {name}"
        );
    }
}

#[tokio::test]
async fn poll_waiters_gauge_counts_long_polls() {
    let app = std::sync::Arc::new(TestApp::new().await);
    let poller = {
        let app = app.clone();
        tokio::spawn(async move { app.poll_with(&["w"], json!({ "wait_ms": 5_000 })).await })
    };
    app.eventually(std::time::Duration::from_secs(3), "poll waiter", || async {
        let text = app.get("/metrics").await.text();
        text.lines()
            .any(|l| l == "chibitempo_poll_waiters 1")
            .then_some(())
    })
    .await;
    app.start_simple("w").await;
    assert_eq!(poller.await.expect("poller").len(), 1);
    let text = app.get("/metrics").await.text();
    assert!(
        text.lines().any(|l| l == "chibitempo_poll_waiters 0"),
        "{text}"
    );
}

// ----- free disk space (`--min-free-disk`) -----------------------------------

#[tokio::test]
async fn low_disk_space_refuses_new_work_with_507() {
    // A watermark far above any disk: the free space is always below it.
    let app = TestApp::build(AppOptions {
        min_free_disk_bytes: 1 << 62,
        ..AppOptions::default()
    })
    .await;
    let r = app
        .post("/v1/runs", json!({ "workflow": "w" }))
        .await
        .assert_problem(StatusCode::INSUFFICIENT_STORAGE, "insufficient_storage");
    assert!(
        r["detail"]
            .as_str()
            .is_some_and(|d| d.contains("--min-free-disk")),
        "{r}"
    );
    let r = app.post("/v1/runs", json!({ "workflow": "w" })).await;
    assert_eq!(r.headers[header::RETRY_AFTER], "10");
    app.post_empty("/v1/schedules/nightly/trigger")
        .await
        .assert_problem(StatusCode::INSUFFICIENT_STORAGE, "insufficient_storage");
    app.post("/v1/runs/nope/signals", json!({ "name": "go" }))
        .await
        .assert_problem(StatusCode::INSUFFICIENT_STORAGE, "insufficient_storage");

    // Workers keep working, reads too.
    let poll = app
        .post(
            "/v1/worker/poll",
            json!({ "worker_id": "w1", "workflows": [{ "name": "w" }], "wait_ms": 0 }),
        )
        .await;
    poll.assert_status(StatusCode::OK);
    app.get("/v1/runs").await.assert_status(StatusCode::OK);
    app.post("/v1/worker/deregister", json!({ "worker_id": "w1" }))
        .await
        .assert_status(StatusCode::OK);
    // Workers declare their schedules before they poll: accepted (they do
    // not fire meanwhile).
    app.put(
        "/v1/schedules/nightly",
        json!({ "cron": "@daily", "workflow": "w" }),
    )
    .await
    .assert_status(StatusCode::CREATED);

    // Ready (heartbeats must keep reaching it), with the reason in the body.
    let r = app.get("/readyz").await;
    r.assert_status(StatusCode::OK);
    let text = r.text();
    assert!(
        text.starts_with("degraded: not enough free disk space"),
        "{text}"
    );
    let metrics = app.get("/metrics").await.text();
    assert!(
        metrics
            .lines()
            .any(|l| l.starts_with("chibitempo_disk_free_bytes ")),
        "{metrics}"
    );
}

// ----- request bodies: budget and deadline ------------------------------------

/// A request body fed through a channel, one chunk per message, of unknown
/// length (like `Transfer-Encoding: chunked`); it ends when the sender is
/// dropped.
struct ChannelBody(tokio::sync::mpsc::Receiver<axum::body::Bytes>);

impl hyper::body::Body for ChannelBody {
    type Data = axum::body::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|chunk| chunk.map(|data| Ok(hyper::body::Frame::data(data))))
    }
}

fn streamed(
    uri: &str,
    token: Option<&str>,
) -> (Request<Body>, tokio::sync::mpsc::Sender<axum::body::Bytes>) {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let mut b = Request::post(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::TRANSFER_ENCODING, "chunked");
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    (b.body(Body::new(ChannelBody(rx))).expect("request"), tx)
}

#[tokio::test]
async fn large_request_bodies_share_a_budget_small_ones_never_wait() {
    use axum::body::Bytes;
    use std::time::{Duration, Instant};
    use tower::ServiceExt as _;

    let app = TestApp::build(AppOptions {
        auth_token: Some("s3cret".to_owned()),
        max_inflight_body_bytes: 128 * 1024,
        ..AppOptions::default()
    })
    .await;
    // An upload of unknown length reserves the body limit, here more than
    // the whole budget: it holds all of it while it arrives.
    let (req, tx) = streamed("/v1/runs", Some("s3cret"));
    let router = app.router.clone();
    let upload = tokio::spawn(async move { router.oneshot(req).await.expect("infallible") });
    tx.send(Bytes::from_static(br#"{"workflow":"upload","#))
        .await
        .expect("send");
    tokio::time::sleep(Duration::from_millis(100)).await;

    // A 100 KiB start_run waits for it...
    let big = json!({ "workflow": "big", "input": "x".repeat(100 * 1024) });
    let waiting = app.post("/v1/runs", big);
    tokio::pin!(waiting);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), waiting.as_mut())
            .await
            .is_err(),
        "a large body did not wait for the budget"
    );
    // ... while small requests go through at once.
    let started = Instant::now();
    let id = app.start_simple("small").await;
    let t = app.poll_one("small").await.expect("task");
    app.post(
        "/v1/worker/heartbeat",
        json!({ "worker_id": "worker-1", "leases": [{ "run_id": id, "lease_id": lease_of(&t) }] }),
    )
    .await
    .assert_status(StatusCode::OK);
    assert!(started.elapsed() < Duration::from_secs(2));
    // Unauthenticated requests are answered before reserving anything.
    let unauthenticated = Request::post("/v1/runs")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(vec![b' '; 100 * 1024]))
        .expect("request");
    app.send(unauthenticated)
        .await
        .assert_problem(StatusCode::UNAUTHORIZED, "unauthorized");

    // Once the upload is complete, the waiting request gets its turn.
    tx.send(Bytes::from_static(br#""input":1}"#))
        .await
        .expect("send");
    drop(tx);
    let uploaded = upload.await.expect("join");
    assert_eq!(uploaded.status(), StatusCode::CREATED);
    waiting.await.assert_status(StatusCode::CREATED);
}

#[tokio::test]
async fn a_request_body_must_arrive_within_the_deadline() {
    use axum::body::Bytes;
    use std::time::{Duration, Instant};

    let app = TestApp::build(AppOptions {
        body_deadline: Some(Duration::from_millis(400)),
        ..AppOptions::default()
    })
    .await;
    // A body that trickles in (never pausing long enough for the 30 s
    // timeout between chunks).
    let (req, tx) = streamed("/v1/runs", None);
    let feeder = tokio::spawn(async move {
        while tx.send(Bytes::from_static(b" ")).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let started = Instant::now();
    let r = app.send(req).await;
    let problem = r.assert_problem(StatusCode::REQUEST_TIMEOUT, "request_timeout");
    // Which limit applied: not the stall timeout's "stopped arriving".
    assert_eq!(
        problem["detail"],
        "the request body did not arrive completely within --body-deadline (400 ms)"
    );
    assert_eq!(r.headers[header::CONNECTION], "close");
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert!(started.elapsed() < Duration::from_secs(10));
    feeder.abort();
    // Bodies that arrive in time are unaffected.
    app.start_simple("w").await;
}
