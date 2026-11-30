use std::time::Duration;

use axum::http::{Method, StatusCode};

use crate::auth::AuthError;

#[derive(Debug, Clone, Copy)]
pub enum LoginChannel {
    Api,
    Admin,
}

#[derive(Debug, Clone, Copy)]
pub enum LoginOutcome {
    Success,
    InvalidCredentials,
    RateLimited,
    Failed,
}

impl LoginOutcome {
    #[must_use]
    pub fn of<T>(result: &Result<T, AuthError>) -> Self {
        match result {
            Ok(_) => Self::Success,
            Err(AuthError::InvalidCredentials) => Self::InvalidCredentials,
            Err(_) => Self::Failed,
        }
    }
}

/// Instruments come from the global meter provider, a no-op until telemetry is initialized.
#[derive(Clone)]
pub struct Metrics {
    http_duration: opentelemetry::metrics::Histogram<f64>,
    logins: opentelemetry::metrics::Counter<u64>,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    #[must_use]
    pub fn new() -> Self {
        let meter = opentelemetry::global::meter("claveso-server");
        Self {
            http_duration: meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_description("Duration of HTTP server requests")
                .with_boundaries(vec![
                    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
                ])
                .build(),
            logins: meter
                .u64_counter("claveso.auth.logins")
                .with_description("Login attempts by channel and outcome")
                .build(),
        }
    }

    pub fn http_request(
        &self,
        method: &Method,
        route: Option<&str>,
        status: StatusCode,
        elapsed: Duration,
    ) {
        use opentelemetry::KeyValue;

        let mut attributes = vec![
            KeyValue::new("http.request.method", method_attribute(method).to_owned()),
            KeyValue::new("http.response.status_code", i64::from(status.as_u16())),
        ];
        if let Some(route) = route {
            attributes.push(KeyValue::new("http.route", route.to_owned()));
        }
        self.http_duration
            .record(elapsed.as_secs_f64(), &attributes);
    }

    pub fn login(&self, channel: LoginChannel, outcome: LoginOutcome) {
        use opentelemetry::KeyValue;

        let channel = match channel {
            LoginChannel::Api => "api",
            LoginChannel::Admin => "admin",
        };
        let outcome = match outcome {
            LoginOutcome::Success => "success",
            LoginOutcome::InvalidCredentials => "invalid_credentials",
            LoginOutcome::RateLimited => "rate_limited",
            LoginOutcome::Failed => "error",
        };
        self.logins.add(
            1,
            &[
                KeyValue::new("claveso.auth.channel", channel),
                KeyValue::new("claveso.auth.outcome", outcome),
            ],
        );
    }
}

/// Unknown methods would add a metric series each; OpenTelemetry names them `_OTHER`.
fn method_attribute(method: &Method) -> &str {
    match *method {
        Method::GET
        | Method::HEAD
        | Method::POST
        | Method::PUT
        | Method::DELETE
        | Method::CONNECT
        | Method::OPTIONS
        | Method::TRACE
        | Method::PATCH => method.as_str(),
        _ => "_OTHER",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_http_methods_collapse_to_other() {
        assert_eq!(method_attribute(&Method::GET), "GET");
        assert_eq!(method_attribute(&Method::PATCH), "PATCH");
        let custom = Method::from_bytes(b"ABC1").unwrap();
        assert_eq!(method_attribute(&custom), "_OTHER");
    }
}
