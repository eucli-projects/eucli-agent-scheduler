//! Local-only CORS middleware for desktop WebView (Tauri) and loopback web clients.
//!
//! Allows trusted local origins (`http(s)://tauri.localhost`, `tauri://localhost`,
//! `http(s)://localhost[:port]`, `http(s)://127.0.0.1[:port]`, `http(s)://[::1][:port]`)
//! to make authenticated cross-origin `fetch` and SSE requests against the scheduler while
//! strictly denying untrusted internet origins.

use std::net::Ipv6Addr;

use axum::body::Body;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE, ORIGIN, VARY,
};
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use url::{Host, Url};

use super::ApiError;

const ALLOWED_METHODS: &str = "GET, POST, PUT, PATCH, DELETE, OPTIONS";
const ALLOWED_HEADERS: &str = "Authorization, Content-Type, Accept, Cache-Control, Last-Event-ID";
const EXPOSED_HEADERS: &str = "Content-Type, Content-Length";
const PREFLIGHT_MAX_AGE: &str = "600";
const VARY_PREFLIGHT: &str =
    "Origin, Access-Control-Request-Method, Access-Control-Request-Headers";

const HEADER_ACR_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-request-private-network");
const HEADER_ACA_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-allow-private-network");

/// Returns `true` iff `origin` is a strictly valid local desktop WebView or loopback origin.
pub(crate) fn is_trusted_local_origin(origin: &str) -> bool {
    let Ok(parsed) = Url::parse(origin) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if !(parsed.path().is_empty() || parsed.path() == "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }

    match (parsed.scheme(), parsed.host()) {
        ("tauri", Some(Host::Domain(domain))) => domain.eq_ignore_ascii_case("localhost"),
        ("http" | "https", Some(Host::Domain(domain))) => {
            domain.eq_ignore_ascii_case("localhost")
                || domain.eq_ignore_ascii_case("tauri.localhost")
        }
        ("http" | "https", Some(Host::Ipv4(ip))) => ip.is_loopback(),
        ("http" | "https", Some(Host::Ipv6(ip))) => ip == Ipv6Addr::LOCALHOST,
        _ => false,
    }
}

/// Outermost router middleware handling CORS preflights before auth and attaching
/// `Access-Control-Allow-Origin` to trusted local responses (including 4xx/5xx & SSE).
pub(crate) async fn cors_middleware(req: Request<Body>, next: Next) -> Response {
    let Some(origin_raw) = req
        .headers()
        .get(ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
    else {
        return next.run(req).await;
    };

    let trusted = is_trusted_local_origin(&origin_raw);

    if req.method() == Method::OPTIONS {
        return handle_preflight(&req, &origin_raw, trusted);
    }

    let mut res = next.run(req).await;
    append_vary_origin(&mut res);
    if trusted && let Ok(origin_val) = HeaderValue::from_str(&origin_raw) {
        let headers = res.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
        headers.insert(
            ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(EXPOSED_HEADERS),
        );
    }
    res
}

fn handle_preflight(req: &Request<Body>, origin: &str, trusted: bool) -> Response {
    if !trusted {
        let mut res = ApiError::forbidden("cross-origin preflight rejected for untrusted origin")
            .into_response();
        res.headers_mut()
            .insert(VARY, HeaderValue::from_static(VARY_PREFLIGHT));
        return res;
    }

    let Ok(origin_val) = HeaderValue::from_str(origin) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let wants_private_network = req
        .headers()
        .get(&HEADER_ACR_PRIVATE_NETWORK)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));

    let mut res = StatusCode::NO_CONTENT.into_response();
    let headers = res.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
    headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(ALLOWED_METHODS),
    );
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(ALLOWED_HEADERS),
    );
    headers.insert(
        ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static(PREFLIGHT_MAX_AGE),
    );
    headers.insert(VARY, HeaderValue::from_static(VARY_PREFLIGHT));
    if wants_private_network {
        headers.insert(HEADER_ACA_PRIVATE_NETWORK, HeaderValue::from_static("true"));
    }
    res
}

fn append_vary_origin(res: &mut Response) {
    let headers = res.headers_mut();
    match headers.get(VARY).and_then(|v| v.to_str().ok()) {
        None => {
            headers.insert(VARY, HeaderValue::from_static("Origin"));
        }
        Some(existing)
            if existing
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("origin")) => {}
        Some(existing) => {
            if let Ok(merged) = HeaderValue::from_str(&format!("{existing}, Origin")) {
                headers.insert(VARY, merged);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_trusted_local_origin;

    #[test]
    fn allows_tauri_and_loopback_origins() {
        for origin in [
            "http://tauri.localhost",
            "https://tauri.localhost",
            "tauri://localhost",
            "http://localhost",
            "http://localhost:1444",
            "https://localhost:5173",
            "http://127.0.0.1",
            "http://127.0.0.1:1444",
            "https://127.0.0.1:9380",
            "http://[::1]:1444",
            "https://[::1]",
        ] {
            assert!(
                is_trusted_local_origin(origin),
                "expected trusted local origin: {origin}"
            );
        }
    }

    #[test]
    fn rejects_external_and_spoofed_origins() {
        for origin in [
            "",
            "null",
            "https://evil.example.com",
            "http://localhost.evil.com",
            "http://tauri.localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "http://localhost@evil.com",
            "http://192.168.1.10:1444",
            "http://tauri.localhost/extra/path",
            "http://localhost:1444?foo=bar",
            "file://localhost",
            "javascript:alert(1)",
        ] {
            assert!(
                !is_trusted_local_origin(origin),
                "expected untrusted origin to be rejected: {origin}"
            );
        }
    }
}
