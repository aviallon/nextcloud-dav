// SPDX-FileCopyrightText: 2026 Nextcloud GmbH and Nextcloud contributors
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Per-request observability logging.
//!
//! One structured line per request, emitted on the existing logger (stdout via
//! `env_logger`) when the response is complete. The line carries only the
//! fields the design specifies — method, route class, outcome, HTTP status,
//! latency, the request path (truncated) and the sorted query parameter
//! NAMES (`query_keys=…`) — so it is safe to leave at `INFO` forever:
//!
//! ```text
//! dav-request method=PROPFIND route=carddav-book outcome=served status=207 latency_ms=0.4 uri=/remote.php/dav/addressbooks/users/alice/contacts/
//! dav-request method=MKCOL route=carddav-book outcome=delegated(method) status=501 latency_ms=0.1 uri=/remote.php/dav/addressbooks/users/alice/contacts
//! dav-request method=GET route=carddav-card outcome=delegated(photo) status=501 latency_ms=0.1 uri=/remote.php/dav/addressbooks/users/alice/contacts/avatar.vcf query_keys=photo
//! dav-request method=GET route=files-listing outcome=refused(404) status=404 latency_ms=0.2 uri=/remote.php/dav/files/alice/nope
//! ```
//!
//! # Redaction (hard constraint)
//!
//! The line is built by [`build_line`] from a [`RequestMeta`] captured by
//! [`extract`]. [`extract`] reads **only** the request method, the request
//! URI path, the query parameter **names** and the fixed fallback-probe
//! marker header; [`build_line`] additionally reads only the response status
//! and the [`Delegation`] reason extension. Neither ever touches the
//! `Authorization` header, `Cookie` headers, token hashes, request bodies,
//! or vCard/event payloads, so none of those can reach the log. The probe
//! marker is read solely to pick the route class and is not itself logged.
//!
//! Query **values** never reach the line either: the sidecar itself reads
//! `requesttoken` out of the query and decrypts it as the session CSRF
//! credential (`src/auth/mod.rs`, `src/auth/session.rs`), so on the
//! session-cookie path the query string is a credential carrier. Names are
//! not secrets; values are — and a truncated value would leak a prefix that
//! looks complete.
//!
//! # Delegation reasons
//!
//! A `501` means nginx replays the request to PHP. [`Delegation`] is attached
//! to the `501` response by the router at the point it decides to delegate
//! (`routes::not_implemented_with`), carrying the reason the router computed
//! there (e.g. `method`, `auth`, `photo`, `generated-book`). The outcome for a
//! `501` is then `delegated(<reason>)`.
//!
//! # Route-class exclusions
//!
//! `/healthz` is probed continuously by kubelet and monitoring without
//! authentication, so its line is emitted at `debug` level, not `info`: the
//! INFO stream stays a record of client traffic, and an in-cluster prober
//! cannot flood it for free.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use std::time::Duration;

/// Truncation limit for the logged path and for the joined `query_keys`
/// field, in characters.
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
/// `report`, `fallback-probe`, `depth`, `target`, `propfind`, `dependency`,
/// `unspecified`); it never carries request data.
#[derive(Debug, Clone)]
pub struct Delegation(pub &'static str);

/// The route class of a request, derived from the method, path and the
/// fallback-probe marker. Mirrors the taxonomy in the design.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteClass {
    DiscoveryRoot,
    DiscoveryPrincipal,
    CarddavHome,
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
            RouteClass::CarddavHome => "carddav-home",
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
            //   [addressbooks, users, <user>]                 -> home (len 3)
            //   [addressbooks, users, <user>, <book>]         -> book (len 4)
            //   [addressbooks, users, <user>, <book>, <card>] -> card (len 5+)
            match segments.len() {
                3 => RouteClass::CarddavHome,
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

/// `text` truncated to [`URI_LIMIT`] characters on a character boundary,
/// marked with a trailing `…` when it was cut — a silently cut field is
/// indistinguishable from a complete one.
fn truncate(text: &str) -> String {
    if text.chars().count() > URI_LIMIT {
        format!("{}…", text.chars().take(URI_LIMIT).collect::<String>())
    } else {
        text.to_string()
    }
}

/// The sorted, de-duplicated query parameter **names** of a query string —
/// never the values.
///
/// The sidecar itself reads `requesttoken` out of the query and decrypts it
/// as the session CSRF credential (`src/auth/mod.rs`, `src/auth/session.rs`),
/// so on the session-cookie path the query string carries a live credential.
/// Names are not secrets; values are, and a truncated value would leak a
/// prefix that looks complete. Names are logged exactly as they arrive on
/// the wire (percent-encoded): `httparse` guarantees they carry no control
/// characters, so they cannot break the line.
fn query_key_names(query: Option<&str>) -> Vec<String> {
    let mut keys: Vec<String> = match query {
        Some(query) => query
            .split('&')
            .filter_map(|pair| {
                let key = pair.split('=').next().unwrap_or_default();
                (!key.is_empty()).then(|| key.to_string())
            })
            .collect(),
        None => Vec::new(),
    };
    keys.sort();
    keys.dedup();
    keys
}

/// The request fields the logger needs, captured before the request body is
/// consumed by the inner service. Capturing them up front (rather than reading
/// the request after `next.run`) is what keeps the middleware redaction-safe:
/// only the method, the path, the query parameter names and the fixed probe
/// marker are read — never a query value.
#[derive(Debug, Clone)]
pub struct RequestMeta {
    method: String,
    /// The path without the query, used for route classification and the
    /// logged `uri=` field.
    path: String,
    /// The sorted, de-duplicated query parameter names for the logged
    /// `query_keys=` field. Values are never captured.
    query_keys: Vec<String>,
    is_probe: bool,
}

/// Captures the redaction-safe request fields for [`build_line`].
pub fn extract(request: &Request<Body>) -> RequestMeta {
    let uri = request.uri();
    RequestMeta {
        method: request.method().as_str().to_string(),
        path: uri.path().to_string(),
        query_keys: query_key_names(uri.query()),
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
    let mut line = format!(
        "dav-request method={} route={} outcome={} status={} latency_ms={latency_ms:.1} uri={}",
        meta.method,
        route.as_str(),
        outcome,
        response.status().as_u16(),
        truncate(&meta.path)
    );
    if !meta.query_keys.is_empty() {
        line.push_str(" query_keys=");
        line.push_str(&truncate(&meta.query_keys.join(",")));
    }
    line
}

/// The axum middleware: captures the redaction-safe request fields, times the
/// inner service, then emits one structured line for the completed request.
pub async fn request_log(request: Request<Body>, next: axum::middleware::Next) -> Response {
    let meta = extract(&request);
    let start = std::time::Instant::now();
    let response = next.run(request).await;
    let latency = start.elapsed();
    let line = build_line(&meta, &response, latency);
    // `/healthz` is probed continuously without authentication: keep its line
    // out of the INFO stream (see the module docs) so probes cannot flood the
    // request log from inside the cluster.
    if classify(&meta.method, &meta.path, meta.is_probe) == RouteClass::Health {
        log::debug!("{line}");
    } else {
        log::info!("{line}");
    }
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
            // The address-book home has its own class: the native-vs-delegated
            // flip must be measurable from the log alone.
            (
                "PROPFIND",
                "/remote.php/dav/addressbooks/users/alice/",
                false,
                RouteClass::CarddavHome,
            ),
            (
                "PROPFIND",
                "/remote.php/dav/addressbooks/users/alice",
                false,
                RouteClass::CarddavHome,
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
    fn query_keys_are_sorted_names_only_and_truncation_is_marked() {
        // The values never enter the meta: only the names, sorted and
        // de-duplicated, exactly as they arrive on the wire.
        let keys = query_key_names(Some("z=1&a=2&Z=3&a=4&flag&empty="));
        assert_eq!(keys, vec!["Z", "a", "empty", "flag", "z"]);
        assert!(query_key_names(None).is_empty());
        assert!(query_key_names(Some("")).is_empty());
        // A bare name (no `=`) is a key; an empty key is dropped.
        assert_eq!(query_key_names(Some("=v&keep")), vec!["keep"]);

        // Truncation is marked, so a cut field is not mistaken for a whole one.
        let long = "x".repeat(URI_LIMIT + 50);
        let cut = truncate(&long);
        assert_eq!(cut.chars().count(), URI_LIMIT + 1);
        assert!(cut.ends_with('…'));
        assert_eq!(truncate("short"), "short");
    }

    #[test]
    fn query_values_never_reach_the_line() {
        // `requesttoken` is the session credential the sidecar itself
        // decrypts (src/auth/mod.rs, src/auth/session.rs): the line may carry
        // the key names, never the values — not even a truncated prefix.
        let request = request_with(
            "GET",
            "/remote.php/dav/files/alice/?requesttoken=SENTINEL-QUERY-SECRET-9f3a1c&photo",
            &[],
        );
        let response = response_with(StatusCode::OK, None);
        let line = build_line(&extract(&request), &response, Duration::from_millis(1));
        assert!(
            line.contains("query_keys=photo,requesttoken"),
            "key names missing or unsorted: {line}"
        );
        assert!(line.contains("uri=/remote.php/dav/files/alice/"), "{line}");
        assert!(!line.contains("SENTINEL"), "query value leaked: {line}");
        assert!(!line.contains("9f3a1c"), "query value suffix leaked: {line}");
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
    fn extract_reads_only_method_path_query_names_and_probe_marker() {
        // extract() must not surface any header value beyond the probe marker,
        // and must not capture a query value at all.
        let request = request_with(
            "GET",
            "/remote.php/dav/files/alice/?q=LEAK-ME-VALUE",
            &[
                ("Authorization", "Bearer LEAK-ME"),
                ("Cookie", "LEAF-ME-TOO"),
            ],
        );
        let meta = extract(&request);
        assert_eq!(meta.method, "GET");
        assert_eq!(meta.path, "/remote.php/dav/files/alice/");
        assert_eq!(meta.query_keys, vec!["q"]);
        assert!(!meta.is_probe);
        // Neither secret appears in any captured field.
        let joined = format!("{}{}{:?}", meta.method, meta.path, meta.query_keys);
        assert!(!joined.contains("LEAK-ME"));
        assert!(!joined.contains("LEAF-ME-TOO"));
        assert!(!joined.contains("LEAK-ME-VALUE"));
    }
}
