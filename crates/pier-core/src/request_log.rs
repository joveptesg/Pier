//! One log line per HTTP request: method, route, status and latency.
//!
//! The route is the matched pattern (`/invitations/{token}`), never the raw
//! path or the query string: some paths and queries carry secrets (invitation
//! tokens, npm web-login session ids, the setup token). A request no route
//! matched is logged as `<no route>`.
//!
//! Server errors (5xx) are logged at `warn`, everything else at `debug`, so the
//! default `info` level stays quiet and `PIER_LOG_LEVEL=info,pier::request_log=debug`
//! shows every request.

use std::time::Instant;

use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;

/// Middleware that logs each request once its response is ready.
pub async fn log_requests(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| "<no route>".to_owned());
    let start = Instant::now();

    let res = next.run(req).await;

    let status = res.status().as_u16();
    let ms = start.elapsed().as_millis() as u64;
    if res.status().is_server_error() {
        tracing::warn!(%method, route = %route, status, ms, "http request failed");
    } else {
        tracing::debug!(%method, route = %route, status, ms, "http request");
    }
    res
}
