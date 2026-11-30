use axum::http::HeaderMap;
use opentelemetry::KeyValue;
use opentelemetry::propagation::Extractor;
use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
use opentelemetry_otlp::{ExporterBuildError, MetricExporter, SpanExporter};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::{LogFormat, LoggingConfig};
use crate::error::TelemetryError;

#[derive(Debug, Default)]
pub struct TelemetryGuard {
    providers: Option<(SdkTracerProvider, SdkMeterProvider)>,
}

impl TelemetryGuard {
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        let Some((tracer, meter)) = self.providers.take() else {
            return;
        };
        if let Err(err) = tracer.shutdown() {
            tracing::warn!(error = %err, "failed to shut down OpenTelemetry tracer provider");
        }
        if let Err(err) = meter.shutdown() {
            tracing::warn!(error = %err, "failed to shut down OpenTelemetry meter provider");
        }
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Exports over OTLP only when `OTEL_EXPORTER_OTLP_ENDPOINT` is set and
/// `OTEL_SDK_DISABLED` is not `true`; otherwise nothing leaves the process.
pub fn init(config: &LoggingConfig) -> Result<TelemetryGuard, TelemetryError> {
    let env_filter = EnvFilter::try_new(&config.filter)
        .map_err(|err| TelemetryError::InvalidFilter(err.to_string()))?;
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());

    let env = |key: &str| std::env::var(key).ok();
    let providers = export_enabled(env).then(build_providers).transpose()?;
    let otel_layer = providers.as_ref().map(|(tracer, _)| {
        // Expected failures (a wrong password) must not paint traces red; 5xx are marked explicitly.
        tracing_opentelemetry::layer()
            .with_error_events_to_status(false)
            .with_tracer(tracer.tracer("claveso-server"))
    });

    let registry = tracing_subscriber::registry()
        .with(env_filter)
        .with(otel_layer);
    let init_result = match config.format {
        LogFormat::Pretty => registry.with(tracing_subscriber::fmt::layer()).try_init(),
        LogFormat::Json => registry
            .with(tracing_subscriber::fmt::layer().json())
            .try_init(),
    };
    init_result.map_err(|err| TelemetryError::InitSubscriber(err.to_string()))?;

    Ok(TelemetryGuard { providers })
}

/// Makes `span` a child of the caller's W3C `traceparent`, if any.
pub fn continue_trace(span: &Span, headers: &HeaderMap) {
    let parent = opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.extract(&HeaderExtractor(headers))
    });
    let _ = span.set_parent(parent);
}

/// Lets log lines be matched to their trace.
#[must_use]
pub fn trace_id(span: &Span) -> Option<String> {
    let context = span.context();
    let span_context = context.span().span_context().clone();
    span_context
        .is_valid()
        .then(|| span_context.trace_id().to_string())
}

fn export_enabled(env: impl Fn(&str) -> Option<String>) -> bool {
    let endpoint_set = env("OTEL_EXPORTER_OTLP_ENDPOINT").is_some_and(|v| !v.trim().is_empty());
    let disabled = env("OTEL_SDK_DISABLED").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    endpoint_set && !disabled
}

fn build_providers() -> Result<(SdkTracerProvider, SdkMeterProvider), TelemetryError> {
    let exporter_error = |err: ExporterBuildError| TelemetryError::OtelExporter(err.to_string());
    let resource = Resource::builder()
        .with_service_name("claveso-server")
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .build();

    let tracer = SdkTracerProvider::builder()
        .with_batch_exporter(
            SpanExporter::builder()
                .with_http()
                .build()
                .map_err(exporter_error)?,
        )
        .with_resource(resource.clone())
        .build();
    let meter = SdkMeterProvider::builder()
        .with_periodic_exporter(
            MetricExporter::builder()
                .with_http()
                .build()
                .map_err(exporter_error)?,
        )
        .with_resource(resource)
        .build();
    // `sqlx-otel` talks to the OpenTelemetry API directly, through these globals.
    opentelemetry::global::set_tracer_provider(tracer.clone());
    opentelemetry::global::set_meter_provider(meter.clone());
    Ok((tracer, meter))
}

struct HeaderExtractor<'a>(&'a HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(axum::http::HeaderName::as_str).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_only_with_an_endpoint_and_not_disabled() {
        let check = |endpoint: Option<&str>, disabled: Option<&str>| {
            export_enabled(|key| match key {
                "OTEL_EXPORTER_OTLP_ENDPOINT" => endpoint.map(ToOwned::to_owned),
                "OTEL_SDK_DISABLED" => disabled.map(ToOwned::to_owned),
                _ => None,
            })
        };
        let endpoint = Some("http://localhost:4318");

        assert!(check(endpoint, None));
        assert!(check(endpoint, Some("false")));
        assert!(!check(None, None));
        assert!(!check(Some("  "), None));
        for disabled in ["true", "TRUE", " True "] {
            assert!(!check(endpoint, Some(disabled)), "{disabled}");
        }
    }
}
