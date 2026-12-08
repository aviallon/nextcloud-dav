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
//!      middleware, not just the line builder.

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
    let _ = app.oneshot(request).await.unwrap();

    let lines: Vec<String> = LINES
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("dav-request"))
        .cloned()
        .collect();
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
}
