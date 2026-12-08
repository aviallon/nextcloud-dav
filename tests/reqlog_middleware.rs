// SPDX-FileCopyrightText: 2026 Nextcloud GmbH and Nextcloud contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Integration test for the per-request logging middleware.
//!
//! Proves, without a database:
//!   1. the middleware emits exactly one structured line per request;
//!   2. a `Delegation` reason attached to a `501` response by the handler
//!      survives `next.run` and is named in the log as `delegated(<reason>)`
//!      (this is the link the unit tests cannot see: does the response
//!      extension actually reach the middleware?);
//!   3. a request carrying `Authorization` / `Cookie` secrets produces lines
//!      containing none of them — end-to-end redaction through the real
//!      middleware, not just the line builder;
//!   4. a request carrying a secret in the QUERY STRING (`requesttoken` is
//!      the session credential the sidecar itself decrypts) produces a line
//!      containing neither the value nor any prefix of it — only the sorted
//!      query KEY names. The positive control (the key names ARE logged) is
//!      what keeps "filtered" from being confused with "never looked at".

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{middleware, Router};
use nextcloud_dav::reqlog::{self, Delegation};
use std::sync::{Mutex, OnceLock};
use tower::ServiceExt;

/// Captured log messages, in order.
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static INIT: OnceLock<()> = OnceLock::new();

struct CaptureLogger;

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            LINES.lock().unwrap().push(record.args().to_string());
        }
    }
    fn flush(&self) {}
}

fn init_logger() {
    INIT.get_or_init(|| {
        log::set_boxed_logger(Box::new(CaptureLogger)).expect("logger installs once per process");
        log::set_max_level(log::LevelFilter::Info);
    });
}

/// Take the captured `dav-request` lines so far and clear the buffer, so
/// each phase of the test asserts on its own requests only (the phases run
/// sequentially inside one test function because the capture buffer is a
/// process-wide static).
fn drain_lines() -> Vec<String> {
    let mut lines = LINES.lock().unwrap();
    let dav: Vec<String> = lines
        .iter()
        .filter(|l| l.contains("dav-request"))
        .cloned()
        .collect();
    lines.clear();
    dav
}

/// Mirrors `routes::not_implemented_with("method")`: a 501 carrying the reason.
async fn delegating_handler() -> Response {
    let mut response = (StatusCode::NOT_IMPLEMENTED, "delegated to PHP\n").into_response();
    response.extensions_mut().insert(Delegation("method"));
    response
}

async fn served_handler() -> Response {
    (StatusCode::MULTI_STATUS, "ok\n").into_response()
}

fn app() -> Router {
    Router::new()
        .route("/healthz", any(served_handler))
        .route(
            "/remote.php/dav/addressbooks/users/alice",
            any(served_handler),
        )
        .route(
            "/remote.php/dav/addressbooks/users/alice/contacts",
            any(delegating_handler),
        )
        .route("/remote.php/dav/files/alice/", any(served_handler))
        .layer(middleware::from_fn(reqlog::request_log))
}

#[tokio::test]
async fn logs_outcome_reason_and_redacts_secrets() {
    init_logger();
    let app = app();

    // Phase 1: header-borne secrets. `requesttoken` is the session CSRF
    // credential the sidecar itself reads out of the query and decrypts
    // (src/auth/mod.rs, src/auth/session.rs), so phase 3 below plants one in
    // the QUERY STRING as well: the line may carry the key names, never the
    // values — and truncation must not leak a prefix that looks complete.
    // Phases run sequentially in this one test because the capture buffer is
    // a process-wide static.
    use base64::Engine;
    let secret = "SUPER-SECRET-APP-PASSWORD-xyz";
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("aviallon:{secret}"));

    // A delegated request (MKCOL on a book) carrying every secret kind.
    let request = Request::builder()
        .method("MKCOL")
        .uri("/remote.php/dav/addressbooks/users/alice/contacts")
        .header("Authorization", format!("Basic {basic}"))
        .header(
            "Cookie",
            "oc<id>=SESSIONSECRET; oc_sessionPassphrase=PASSSECRET",
        )
        .body(Body::empty())
        .unwrap();
    let _ = app.clone().oneshot(request).await.unwrap();

    // A served request, also carrying a secret.
    let request = Request::builder()
        .method("PROPFIND")
        .uri("/remote.php/dav/files/alice/")
        .header("Authorization", format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap();
    let _ = app.clone().oneshot(request).await.unwrap();

    let lines = drain_lines();
    assert_eq!(lines.len(), 2, "one line per request: {lines:?}");

    // The delegated request names the reason the handler attached.
    let delegated = lines
        .iter()
        .find(|l| l.contains("status=501"))
        .expect("a 501 line");
    assert!(
        delegated.contains("outcome=delegated(method)"),
        "reason did not propagate: {delegated}"
    );
    assert!(delegated.contains("route=carddav-book"), "{delegated}");
    assert!(delegated.contains("method=MKCOL"), "{delegated}");

    // The served request.
    let served = lines
        .iter()
        .find(|l| l.contains("status=207"))
        .expect("a 207 line");
    assert!(served.contains("outcome=served"), "{served}");
    assert!(served.contains("route=files-listing"), "{served}");

    // End-to-end redaction: no secret from either request appears anywhere.
    for line in &lines {
        assert!(!line.contains(secret), "secret leaked: {line}");
        assert!(!line.contains("SESSIONSECRET"), "cookie leaked: {line}");
        assert!(!line.contains("PASSSECRET"), "session leaked: {line}");
        assert!(
            !line.contains("Authorization"),
            "header name leaked: {line}"
        );
        assert!(!line.contains(&basic), "basic auth leaked: {line}");
    }

    // Phase 2: a secret planted in the QUERY STRING. The logged line must
    // carry the sorted query KEY names (positive control: the query was seen,
    // so "filtered" cannot be confused with "never read") and neither the
    // sentinel value nor any prefix of it.
    const SENTINEL: &str = "SENTINEL-QUERY-SECRET-9f3a1c";
    let request = Request::builder()
        .method("PROPFIND")
        .uri(format!(
            "/remote.php/dav/files/alice/?requesttoken={SENTINEL}&access_token={SENTINEL}&photo"
        ))
        .body(Body::empty())
        .unwrap();
    let _ = app.clone().oneshot(request).await.unwrap();

    let lines = drain_lines();
    assert_eq!(lines.len(), 1, "one line per request: {lines:?}");
    let line = &lines[0];
    assert!(
        line.contains("query_keys=access_token,photo,requesttoken"),
        "query key names missing or unsorted: {line}"
    );
    assert!(
        line.contains("uri=/remote.php/dav/files/alice/"),
        "path missing: {line}"
    );
    // No value, nor any prefix of one, appears anywhere in the line.
    for prefix_len in [SENTINEL.len(), SENTINEL.len() / 2, 8] {
        let prefix = &SENTINEL[..prefix_len];
        assert!(
            !line.contains(prefix),
            "query value prefix {prefix:?} leaked: {line}"
        );
    }
    assert!(
        !line.contains(&format!("requesttoken={SENTINEL}")),
        "{line}"
    );

    // Phase 3: the address-book home is logged as its own route class, so the
    // native-vs-delegated flip is measurable from the log alone.
    let request = Request::builder()
        .method("PROPFIND")
        .uri("/remote.php/dav/addressbooks/users/alice/")
        .body(Body::empty())
        .unwrap();
    let _ = app.clone().oneshot(request).await.unwrap();
    let lines = drain_lines();
    assert_eq!(lines.len(), 1, "one line per request: {lines:?}");
    assert!(
        lines[0].contains("route=carddav-home"),
        "home not classified: {}",
        lines[0]
    );

    // Phase 4: `/healthz` is probed continuously without auth — its line goes
    // to debug, so the INFO stream (what this capture logger sees) stays free
    // of probe noise.
    let request = Request::builder()
        .method("GET")
        .uri("/healthz")
        .body(Body::empty())
        .unwrap();
    let _ = app.oneshot(request).await.unwrap();
    let lines = drain_lines();
    assert!(
        lines.is_empty(),
        "/healthz must not produce an INFO line: {lines:?}"
    );
}
