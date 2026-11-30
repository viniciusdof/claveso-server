use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::{LogFormat, LoggingConfig};
use crate::error::TelemetryError;

/// Flushes telemetry exporters on shutdown.
#[derive(Debug, Default)]
pub struct TelemetryGuard {
    #[cfg(feature = "otel")]
    tracer_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
}

impl TelemetryGuard {
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    #[cfg(feature = "otel")]
    fn shutdown_inner(&mut self) {
        if let Some(provider) = self.tracer_provider.take()
            && let Err(err) = provider.shutdown()
        {
            tracing::warn!(error = %err, "failed to shut down OpenTelemetry tracer provider");
        }
    }

    #[cfg(not(feature = "otel"))]
    #[expect(clippy::unused_self, reason = "uses self with the `otel` feature")]
    fn shutdown_inner(&mut self) {}
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Initializes `tracing`, plus OTLP/HTTP if `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
pub fn init(config: &LoggingConfig) -> Result<TelemetryGuard, TelemetryError> {
    let env_filter = EnvFilter::try_new(&config.filter)
        .map_err(|err| TelemetryError::InvalidFilter(err.to_string()))?;

    #[cfg(feature = "otel")]
    let (otel_layer, tracer_provider) = build_otel_layer()?;

    let registry = tracing_subscriber::registry().with(env_filter);

    #[cfg(feature = "otel")]
    let registry = registry.with(otel_layer);

    let init_result = match config.format {
        LogFormat::Pretty => registry.with(tracing_subscriber::fmt::layer()).try_init(),
        LogFormat::Json => registry
            .with(tracing_subscriber::fmt::layer().json())
            .try_init(),
    };

    init_result.map_err(|err| TelemetryError::InitSubscriber(err.to_string()))?;

    Ok(TelemetryGuard {
        #[cfg(feature = "otel")]
        tracer_provider,
    })
}

#[cfg(feature = "otel")]
type OtelLayer<S> =
    Option<tracing_opentelemetry::OpenTelemetryLayer<S, opentelemetry_sdk::trace::Tracer>>;

#[cfg(feature = "otel")]
fn build_otel_layer<S>() -> Result<
    (
        OtelLayer<S>,
        Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    ),
    TelemetryError,
>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    use opentelemetry::KeyValue;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_otlp::SpanExporter;
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::trace::SdkTracerProvider;

    let endpoint_configured =
        std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_ok_and(|v| !v.trim().is_empty());

    if !endpoint_configured {
        return Ok((None, None));
    }

    let exporter = SpanExporter::builder()
        .with_http()
        .build()
        .map_err(|err| TelemetryError::OtelExporter(err.to_string()))?;

    let resource = Resource::builder()
        .with_service_name("claveso-server")
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .build();

    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build();

    let tracer = provider.tracer("claveso-server");
    let layer = tracing_opentelemetry::layer().with_tracer(tracer);

    Ok((Some(layer), Some(provider)))
}
