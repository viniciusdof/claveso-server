use std::net::SocketAddr;
use std::time::Instant;

use axum::extract::{ConnectInfo, MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use tracing::Instrument as _;
use tracing::field::Empty;

use crate::http::client_ip::client_ip;
use crate::state::AppState;
use crate::telemetry;

const PROBES: [&str; 2] = ["/healthz", "/readyz"];

pub async fn observe(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned());
    let started = Instant::now();

    if route
        .as_deref()
        .is_some_and(|route| PROBES.contains(&route))
    {
        let response = next.run(request).await;
        let elapsed = started.elapsed();
        state
            .metrics()
            .http_request(&method, route.as_deref(), response.status(), elapsed);
        return response;
    }

    let client = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| {
            client_ip(
                peer.ip(),
                request.headers(),
                &state.config().server.trusted_proxies,
            )
            .to_string()
        });
    let name = match &route {
        Some(route) => format!("{method} {route}"),
        None => method.to_string(),
    };
    let span = tracing::info_span!(
        "http.request",
        otel.name = name,
        otel.kind = "server",
        otel.status_code = Empty,
        http.request.method = %method,
        http.route = route.as_deref(),
        url.path = logged_path(route.as_deref(), request.uri().path()),
        client.address = client.as_deref(),
        http.response.status_code = Empty,
        trace_id = Empty,
    );
    telemetry::continue_trace(&span, request.headers());
    if let Some(trace_id) = telemetry::trace_id(&span) {
        span.record("trace_id", trace_id);
    }

    let response = next.run(request).instrument(span.clone()).await;
    let elapsed = started.elapsed();
    let status = response.status();
    span.record("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        span.record("otel.status_code", "ERROR");
    }
    span.in_scope(|| {
        tracing::info!(
            status = status.as_u16(),
            latency_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            "request completed"
        );
    });
    state
        .metrics()
        .http_request(&method, route.as_deref(), status, elapsed);
    response
}

fn logged_path<'a>(route: Option<&'a str>, path: &'a str) -> &'a str {
    match route {
        Some(route) if route.contains("{state}") => route,
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::logged_path;

    #[test]
    fn oauth_states_never_reach_the_logged_path() {
        let route = "/account/connections/{id}/callback/{state}";
        assert_eq!(
            logged_path(
                Some(route),
                "/account/connections/lastfm/callback/signed-state"
            ),
            route
        );
        assert_eq!(
            logged_path(Some("/api/v1/tracks/{id}"), "/api/v1/tracks/42"),
            "/api/v1/tracks/42"
        );
        assert_eq!(logged_path(None, "/nowhere"), "/nowhere");
    }
}
