use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};

use crate::http::error::HttpError;

pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_HEADERS: usize = 100;
pub const MAX_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_CONNECTIONS: usize = 1024;
pub const MAX_CONCURRENT_REQUESTS: usize = 256;
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_BODY_BYTES: usize = 64 * 1024;
pub const MAX_HISTORY_BODY_BYTES: usize = 512 * 1024;
pub const MAX_PLAYLIST_BODY_BYTES: usize = 1024 * 1024;

pub(crate) fn is_stream(request: &Request) -> bool {
    let path = request.uri().path();
    path.starts_with("/api/v1/tracks/") && path.ends_with("/stream")
}

pub async fn timeout(State(after): State<Duration>, request: Request, next: Next) -> Response {
    if is_stream(&request) {
        return next.run(request).await;
    }
    match tokio::time::timeout(after, next.run(request)).await {
        Ok(response) => response,
        Err(_) => HttpError::new(
            StatusCode::REQUEST_TIMEOUT,
            "timeout",
            "The request took too long",
        )
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::middleware;
    use axum::routing::get;
    use tower::ServiceExt as _;

    use super::*;

    fn app(after: Duration, sleep: Duration) -> Router {
        Router::new()
            .route(
                "/slow",
                get(move || async move { tokio::time::sleep(sleep).await }),
            )
            .route(
                "/api/v1/tracks/1/stream",
                get(move || async move { tokio::time::sleep(sleep).await }),
            )
            .layer(middleware::from_fn_with_state(after, timeout))
    }

    #[tokio::test]
    async fn slow_handlers_answer_408() {
        let response = app(Duration::from_millis(20), Duration::from_millis(200))
            .oneshot(Request::get("/slow").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn streaming_routes_are_not_timed_out() {
        let response = app(Duration::from_millis(20), Duration::from_millis(200))
            .oneshot(
                Request::get("/api/v1/tracks/1/stream")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
