// SPDX-FileCopyrightText: 2026 Nextcloud GmbH and Nextcloud contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Per-request observability logging.
//!
//! One structured line per request, emitted on the existing logger (stdout via
//! `env_logger`) when the response is complete. The line carries only the
//! fields the design specifies — method, route class, outcome, HTTP status,
//! latency and the request URI (path + query, truncated) — so it is safe to
//! leave at `INFO` forever:
//!
//! ```text
//! dav-request method=PROPFIND route=carddav-book outcome=served status=207 latency_ms=0.4 uri=/remote.php/dav/addressbooks/users/alice/contacts/
//! dav-request method=MKCOL route=carddav-book outcome=delegated(method) status=501 latency_ms=0.1 uri=/remote.php/dav/addressbooks/users/alice/contacts
//! dav-request method=GET route=files-listing outcome=refused(404) status=404 latency_ms=0.2 uri=/remote.php/dav/files/alice/nope
//! ```
//!
//! # Redaction (hard constraint)
//!
//! The line is built by [`build_line`] from a [`RequestMeta`] captured by
//! [`extract`]. [`extract`] reads **only** the request method, the request URI
//! (path + query) and the fixed fallback-probe marker header; [`build_line`]
//! additionally reads only the response status and the [`Delegation`] reason
//! extension. Neither ever touches the `Authorization` header, `Cookie`
//! headers, token hashes, request bodies, or vCard/event payloads, so none of
//! those can reach the log. The probe marker is read solely to pick the route
//! class and is not itself logged.
//!
//! # Delegation reasons
//!
//! A `501` means nginx replays the request to PHP. [`Delegation`] is attached
//! to the `501` response by the router at the point it decides to delegate
//! (`routes::not_implemented_with`), carrying the reason the router computed
//! there (e.g. `method`, `auth`, `photo`, `generated-book`). The outcome for a
//! `501` is then `delegated(<reason>)`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use std::time::Duration;

/// Truncation limit for the logged URI (path + query), in characters.
const URI_LIMIT: usize = 200;

/// The marker header the sidecar's own PHP-fallback probe carries
/// (`crate::php::FALLBACK_HEADER`). Duplicated here as a literal to keep this
/// module free of crate-internal imports; it is a fixed, non-secret constant.
const FALLBACK_PROBE_HEADER: &str = "x-nextcloud-dav-fallback";

/// A response extension recording **why** a `501` was delegated to PHP.
///
/// Attached by the router at each delegation decision so the request log can
/// name the reason instead of guessing. The value is a short, fixed token
/// (`method`, `auth`, `photo`, `export`, `generated-book`, `writes-disabled`,
/// `report`, `fallback-probe`, `depth`, `target`, `propfind`, `unspecified`);
/// it never carries request data.
#[derive(Debug, Clone)]
pub struct Delegation(pub &'static str);

/// The route class of a request, derived from the method, path and the
/// fallback-probe marker. Mirrors the taxonomy in the design.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteClass {
    DiscoveryRoot,
    DiscoveryPrincipal,
    CarddavBook,
    CarddavCard,
    CarddavReport,
    CaldavHome,
    CaldavCalendar,
    CaldavObject,
    FilesListing,
    FallbackProbe,
    Health,
    Other,
}

impl RouteClass {
    /// The stable token used in the log line.
    pub fn as_str(self) -> &'static str {
        match self {
            RouteClass::DiscoveryRoot => "discovery-root",
            RouteClass::DiscoveryPrincipal => "discovery-principal",
            RouteClass::CarddavBook => "carddav-book",
            RouteClass::CarddavCard => "carddav-card",
            RouteClass::CarddavReport => "carddav-report",
            RouteClass::CaldavHome => "caldav-home",
            RouteClass::CaldavCalendar => "caldav-calendar",
            RouteClass::CaldavObject => "caldav-object",
            RouteClass::FilesListing => "files-listing",
            RouteClass::FallbackProbe => "fallback-probe",
            RouteClass::Health => "health",
            RouteClass::Other => "other",
        }
    }
}

/// Classifies a request into its route class.
///
/// `is_probe` is true when the request carries the sidecar's own fallback-probe
/// marker; that wins over the path because the probe targets the DAV root but
/// is observably distinct. `path` must be the path **without** the query.
pub fn classify(method: &str, path: &str, is_probe: bool) -> RouteClass {
    if is_probe {
        return RouteClass::FallbackProbe;
    }
    if path == "/healthz" {
        return RouteClass::Health;
    }
    // Strip the DAV prefix and split into non-empty segments.
    let rest = match path.strip_prefix("/remote.php/dav") {
        Some(rest) => rest.trim_start_matches('/'),
        None => return RouteClass::Other,
    };
    let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();

    match segments.first().copied() {
        Some("files") => RouteClass::FilesListing,
        Some("principals") => RouteClass::DiscoveryPrincipal,
        Some("calendars") => match segments.len() {
            // segments[0] is "calendars", so:
            //   [calendars, <user>]                    -> home            (len 2)
            //   [calendars, <user>, <calendar>]        -> calendar        (len 3)
            //   [calendars, <user>, <calendar>, <obj>] -> object          (len 4+)
            2 => RouteClass::CaldavHome,
            3 => RouteClass::CaldavCalendar,
            n if n >= 4 => RouteClass::CaldavObject,
            _ => RouteClass::Other,
        },
        Some("addressbooks") => {
            if method == "REPORT" {
                return RouteClass::CarddavReport;
            }
            // segments[0] is "addressbooks", so:
            //   [addressbooks, users, <user>]               -> home (no dedicated class) (len 3)
            //   [addressbooks, users, <user>, <book>]       -> book                      (len 4)
            //   [addressbooks, users, <user>, <book>, <card>] -> card                    (len 5+)
            match segments.len() {
                4 => RouteClass::CarddavBook,
                n if n >= 5 => RouteClass::CarddavCard,
                _ => RouteClass::Other,
            }
        }
        // The DAV root itself (no further segments).
        None => RouteClass::DiscoveryRoot,
        _ => RouteClass::Other,
    }
}

/// The outcome token: `served`, `delegated(<reason>)` or `refused(<status>)`.
pub fn outcome(status: StatusCode, delegation: Option<&str>) -> String {
    if status == StatusCode::NOT_IMPLEMENTED {
        format!("delegated({})", delegation.unwrap_or("unspecified"))
    } else if status.is_success() || status.is_redirection() {
        "served".to_string()
    } else {
        format!("refused({})", status.as_u16())
    }
}

/// Builds the request URI (path + query) for the log line, truncated to
/// [`URI_LIMIT`] characters on a character boundary.
fn format_uri(path: &str, query: Option<&str>) -> String {
    let mut uri = path.to_string();
    if let Some(query) = query.filter(|q| !q.is_empty()) {
        uri.push('?');
        uri.push_str(query);
    }
    if uri.chars().count() > URI_LIMIT {
        uri = uri.chars().take(URI_LIMIT).collect();
    }
    uri
}

/// The request fields the logger needs, captured before the request body is
/// consumed by the inner service. Capturing them up front (rather than reading
/// the request after `next.run`) is what keeps the middleware redaction-safe:
/// only the method, the URI and the fixed probe marker are read.
#[derive(Debug, Clone)]
pub struct RequestMeta {
    method: String,
    /// The path without the query, used for route classification.
    path: String,
    /// The path + query, truncated, used in the log line.
    uri: String,
    is_probe: bool,
}

/// Captures the redaction-safe request fields for [`build_line`].
pub fn extract(request: &Request<Body>) -> RequestMeta {
    let uri = request.uri();
    RequestMeta {
        method: request.method().as_str().to_string(),
        path: uri.path().to_string(),
        uri: format_uri(uri.path(), uri.query()),
        is_probe: request.headers().contains_key(FALLBACK_PROBE_HEADER),
    }
}

/// Builds the single structured log line for a completed request.
///
/// Reads nothing beyond the captured [`RequestMeta`], the response status and
/// the [`Delegation`] reason — so the redaction constraint holds by
/// construction. Exposed for tests; the middleware calls it and emits the
/// result on the logger.
pub fn build_line(meta: &RequestMeta, response: &Response, latency: Duration) -> String {
    let route = classify(&meta.method, &meta.path, meta.is_probe);
    let delegation = response.extensions().get::<Delegation>().map(|d| d.0);
    let outcome = outcome(response.status(), delegation);
    let latency_ms = latency.as_secs_f64() * 1000.0;
    format!(
        "dav-request method={} route={} outcome={} status={} latency_ms={latency_ms:.1} uri={}",
        meta.method,
        route.as_str(),
        outcome,
        response.status().as_u16(),
        meta.uri
    )
}

/// The axum middleware: captures the redaction-safe request fields, times the
/// inner service, then emits one structured line for the completed request.
pub async fn request_log(request: Request<Body>, next: axum::middleware::Next) -> Response {
    let meta = extract(&request);
    let start = std::time::Instant::now();
    let response = next.run(request).await;
    let latency = start.elapsed();
    log::info!("{}", build_line(&meta, &response, latency));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use axum::response::IntoResponse;

    fn request_with(method: &str, uri: &str, headers: &[(&str, &str)]) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(Body::empty()).unwrap()
    }

    fn response_with(status: StatusCode, delegation: Option<&'static str>) -> Response {
        let mut response = (status, "body").into_response();
        if let Some(reason) = delegation {
            response.extensions_mut().insert(Delegation(reason));
        }
        response
    }

    #[test]
    fn classifies_every_route_class() {
        let cases = [
            (
                "PROPFIND",
                "/remote.php/dav",
                false,
                RouteClass::DiscoveryRoot,
            ),
            (
                "PROPFIND",
                "/remote.php/dav/",
                false,
                RouteClass::DiscoveryRoot,
            ),
            (
                "PROPFIND",
                "/remote.php/dav/principals/users/alice",
                false,
                RouteClass::DiscoveryPrincipal,
            ),
            (
                "PROPFIND",
                "/remote.php/dav/addressbooks/users/alice/contacts/",
                false,
                RouteClass::CarddavBook,
            ),
            (
                "GET",
                "/remote.php/dav/addressbooks/users/alice/contacts/card.vcf",
                false,
                RouteClass::CarddavCard,
            ),
            (
                "REPORT",
                "/remote.php/dav/addressbooks/users/alice/contacts",
                false,
                RouteClass::CarddavReport,
            ),
            (
                "PROPFIND",
                "/remote.php/dav/calendars/alice/",
                false,
                RouteClass::CaldavHome,
            ),
            (
                "PROPFIND",
                "/remote.php/dav/calendars/alice/work/",
                false,
                RouteClass::CaldavCalendar,
            ),
            (
                "REPORT",
                "/remote.php/dav/calendars/alice/work/obj.ics",
                false,
                RouteClass::CaldavObject,
            ),
            (
                "PROPFIND",
                "/remote.php/dav/files/alice/",
                false,
                RouteClass::FilesListing,
            ),
            ("GET", "/healthz", false, RouteClass::Health),
            (
                "PROPFIND",
                "/remote.php/dav",
                true,
                RouteClass::FallbackProbe,
            ),
            ("GET", "/something/else", false, RouteClass::Other),
            // The address-book home has no dedicated class in the taxonomy.
            (
                "PROPFIND",
                "/remote.php/dav/addressbooks/users/alice/",
                false,
                RouteClass::Other,
            ),
        ];
        for (method, path, probe, expected) in cases {
            assert_eq!(
                classify(method, path, probe),
                expected,
                "{method} {path} probe={probe}"
            );
        }
    }

    #[test]
    fn outcome_tokens() {
        assert_eq!(outcome(StatusCode::MULTI_STATUS, None), "served");
        assert_eq!(outcome(StatusCode::OK, None), "served");
        assert_eq!(outcome(StatusCode::NOT_FOUND, None), "refused(404)");
        assert_eq!(outcome(StatusCode::UNAUTHORIZED, None), "refused(401)");
        assert_eq!(
            outcome(StatusCode::NOT_IMPLEMENTED, Some("method")),
            "delegated(method)"
        );
        assert_eq!(
            outcome(StatusCode::NOT_IMPLEMENTED, None),
            "delegated(unspecified)"
        );
    }

    #[test]
    fn uri_is_path_plus_query_and_truncated() {
        let long_query = "x".repeat(300);
        let uri = format_uri("/remote.php/dav/files/alice/", Some(&long_query));
        assert_eq!(uri.chars().count(), URI_LIMIT);
        assert!(uri.starts_with("/remote.php/dav/files/alice/?xxx"));

        assert_eq!(format_uri("/a", None), "/a");
        assert_eq!(format_uri("/a", Some("")), "/a");
        assert_eq!(format_uri("/a", Some("b=1")), "/a?b=1");
    }

    #[test]
    fn redacts_authorization_cookie_token_and_body() {
        // A request carrying every secret the hard constraint names.
        let secret_user = "aviallon";
        let secret_password = "SUPER-SECRET-APP-PASSWORD-abc123";
        use base64::Engine;
        let basic = base64::engine::general_purpose::STANDARD
            .encode(format!("{secret_user}:{secret_password}"));
        let request = request_with(
            "PROPFIND",
            "/remote.php/dav/addressbooks/users/alice/contacts/",
            &[
                ("Authorization", &format!("Basic {basic}")),
                (
                    "Cookie",
                    "oc<instanceid>=SESSIONVALUE; oc_sessionPassphrase=PASSPHRASEVALUE",
                ),
                ("X-User-API-Token", "tok-hash-deadbeef"),
            ],
        );
        // A 501 carrying a delegation reason.
        let response = response_with(StatusCode::NOT_IMPLEMENTED, Some("method"));
        let line = build_line(&extract(&request), &response, Duration::from_millis(1));

        // The line must contain the allowed fields ...
        assert!(line.contains("method=PROPFIND"));
        assert!(line.contains("route=carddav-book"));
        assert!(line.contains("outcome=delegated(method)"));
        assert!(line.contains("status=501"));
        assert!(line.contains("uri=/remote.php/dav/addressbooks/users/alice/contacts/"));
        // ... and NONE of the secrets.
        assert!(!line.contains(secret_password), "password leaked: {line}");
        assert!(!line.contains(&basic), "basic auth leaked: {line}");
        assert!(!line.contains("SESSIONVALUE"), "cookie leaked: {line}");
        assert!(!line.contains("PASSPHRASEVALUE"), "session leaked: {line}");
        assert!(!line.contains("tok-hash-deadbeef"), "token leaked: {line}");
        assert!(
            !line.contains("Authorization"),
            "header name leaked: {line}"
        );
        assert!(!line.contains("Cookie"), "cookie header leaked: {line}");
        assert!(
            !line.contains("SUPER-SECRET"),
            "secret prefix leaked: {line}"
        );
    }

    #[test]
    fn served_line_has_no_delegation_and_no_secrets() {
        let request = request_with(
            "GET",
            "/remote.php/dav/files/alice/report.pdf",
            &[("Authorization", "Bearer SUPER-SECRET-TOKEN")],
        );
        let response = response_with(StatusCode::OK, None);
        let line = build_line(&extract(&request), &response, Duration::from_micros(250));
        assert!(line.contains("outcome=served"));
        assert!(line.contains("route=files-listing"));
        assert!(line.contains("status=200"));
        assert!(!line.contains("SUPER-SECRET-TOKEN"));
        assert!(!line.contains("delegated"));
    }

    #[test]
    fn extract_reads_only_method_uri_and_probe_marker() {
        // extract() must not surface any header value beyond the probe marker.
        let request = request_with(
            "GET",
            "/remote.php/dav/files/alice/?q=1",
            &[
                ("Authorization", "Bearer LEAK-ME"),
                ("Cookie", "LEAF-ME-TOO"),
            ],
        );
        let meta = extract(&request);
        assert_eq!(meta.method, "GET");
        assert_eq!(meta.path, "/remote.php/dav/files/alice/");
        assert_eq!(meta.uri, "/remote.php/dav/files/alice/?q=1");
        assert!(!meta.is_probe);
        // Neither secret appears in any captured field.
        let joined = format!("{}{}{}", meta.method, meta.path, meta.uri);
        assert!(!joined.contains("LEAK-ME"));
        assert!(!joined.contains("LEAF-ME-TOO"));
    }
}
