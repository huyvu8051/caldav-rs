//! OpenTelemetry wiring: spans, metrics and log events over OTLP.
//!
//! Configured entirely from the environment, and absent by default. With no
//! `OTEL_EXPORTER_OTLP_ENDPOINT` this installs exactly the subscriber the
//! server had before any of this existed -- `tracing_subscriber::fmt` with an
//! env filter -- and builds no exporter, no batch processor and no background
//! task. That is not a courtesy to local development; it is the only
//! behaviour that is safe when the collector is simply absent. An exporter
//! built against nothing retries on a timer forever, and a server whose
//! telemetry is load-bearing for its own startup is worse instrumented than
//! one with no telemetry at all.
//!
//! The shape here deliberately matches notion-caldav-saas, which is the
//! other Rust service exporting into this cluster: same crate versions, same
//! async-runtime processors, same `OTEL_SERVICE_NAME` handling. Two services
//! inventing two different conventions for the same Alloy collector is how a
//! dashboard ends up needing two queries for one question.

use std::env;
use std::time::Duration;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// What the resource is called when `OTEL_SERVICE_NAME` says nothing.
const DEFAULT_SERVICE_NAME: &str = "caldav-rs";

/// Holds the providers for the process lifetime; `Drop` flushes whatever is
/// still queued. Best effort: a SIGKILL skips it and loses the last interval,
/// which is the same trade the database pool already makes.
pub struct OtelGuard {
    tracer_provider: opentelemetry_sdk::trace::SdkTracerProvider,
    logger_provider: opentelemetry_sdk::logs::SdkLoggerProvider,
    meter_provider: opentelemetry_sdk::metrics::SdkMeterProvider,
}

impl Drop for OtelGuard {
    fn drop(&mut self) {
        // `eprintln!` rather than `tracing`: the subscriber this guard feeds
        // is being torn down around it, so a log line here can land nowhere.
        if let Err(e) = self.tracer_provider.shutdown() {
            eprintln!("failed to shut down OTel tracer provider: {e}");
        }
        if let Err(e) = self.meter_provider.shutdown() {
            eprintln!("failed to shut down OTel meter provider: {e}");
        }
        if let Err(e) = self.logger_provider.shutdown() {
            eprintln!("failed to shut down OTel logger provider: {e}");
        }
    }
}

fn env_filter() -> tracing_subscriber::EnvFilter {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,sqlx=warn".into());

    // `CALDAV_WIRE_LOG` has to raise its own module's level or it does
    // nothing at all.
    //
    // The wire layer logs at DEBUG, and every deployment of this server runs
    // at `info`. So setting the variable installed the middleware -- which
    // buffers both bodies in order to log them -- and then discarded every
    // line it produced. The startup banner said "every request and response
    // body is going to the log" while the log stayed empty, which is the
    // worst of the three possible outcomes: the cost was paid, the evidence
    // was not collected, and the operator was told otherwise.
    //
    // Found while debugging a real interop failure, where it cost an hour of
    // looking at an empty file. Nobody sets this variable and wants silence.
    if crate::wire::enabled() {
        return filter.add_directive(
            "caldav_rs::wire=debug"
                .parse()
                .expect("a literal directive parses"),
        );
    }
    filter
}

/// Installs the subscriber, and the OTLP pipeline when one is configured.
///
/// Returns `None` when there is no endpoint, which is also the signal that
/// nothing needs flushing on the way out.
pub fn init() -> Option<OtelGuard> {
    // Both spellings, because the SDK honours both and a deployment that sets
    // only the traces-specific one would otherwise get a stdout-only server
    // with no hint as to why.
    let configured = env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .or_else(|| env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").ok())
        .filter(|s| !s.trim().is_empty());

    let Some(endpoint) = configured else {
        tracing_subscriber::registry()
            .with(env_filter())
            .with(tracing_subscriber::fmt::layer())
            .init();
        tracing::info!(
            "OTEL_EXPORTER_OTLP_ENDPOINT is not set; spans, metrics and logs stay on stdout"
        );
        return None;
    };

    let service_name =
        env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| DEFAULT_SERVICE_NAME.to_string());
    let resource = opentelemetry_sdk::Resource::builder()
        .with_service_name(service_name.clone())
        .build();

    // The async-runtime variants, not the defaults. The default batch
    // processor spawns a plain `std::thread` with no Tokio reactor on it, and
    // the reqwest client underneath the OTLP exporter panics with "there is
    // no reactor running" the first time it tries to do I/O from there. This
    // is written down in notion-caldav-saas's own telemetry setup, where it
    // was learned in production rather than from the docs.
    let span_exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()
        .expect("OTLP span exporter");
    let span_processor =
        opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor::builder(
            span_exporter,
            opentelemetry_sdk::runtime::Tokio,
        )
        .build();
    let tracer_provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_sampler(sampler_from_env())
        .with_span_processor(span_processor)
        .with_resource(resource.clone())
        .build();
    let tracer = tracer_provider.tracer(DEFAULT_SERVICE_NAME);

    let log_exporter = opentelemetry_otlp::LogExporter::builder()
        .with_http()
        .build()
        .expect("OTLP log exporter");
    let log_processor =
        opentelemetry_sdk::logs::log_processor_with_async_runtime::BatchLogProcessor::builder(
            log_exporter,
            opentelemetry_sdk::runtime::Tokio,
        )
        .build();
    let logger_provider = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
        .with_log_processor(log_processor)
        .with_resource(resource.clone())
        .build();

    let metric_exporter = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .build()
        .expect("OTLP metric exporter");
    let metric_reader =
        opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader::builder(
            metric_exporter,
            opentelemetry_sdk::runtime::Tokio,
        )
        .with_interval(export_interval())
        .build();
    let meter_provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
        .with_reader(metric_reader)
        .with_resource(resource)
        .build();
    // Installed globally so `crate::metrics` can reach it from the handlers
    // and the store without a `Meter` threaded through `AppState` and every
    // call site in between.
    opentelemetry::global::set_meter_provider(meter_provider.clone());

    let otel_log_layer = OpenTelemetryTracingBridge::new(&logger_provider);

    tracing_subscriber::registry()
        .with(env_filter())
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_opentelemetry::layer().with_tracer(tracer))
        .with(otel_log_layer)
        .init();

    tracing::info!(
        %endpoint,
        service.name = %service_name,
        "OTLP export is on: spans, metrics and log events"
    );

    Some(OtelGuard {
        tracer_provider,
        logger_provider,
        meter_provider,
    })
}

/// `OTEL_METRIC_EXPORT_INTERVAL`, in milliseconds, per the OTel environment
/// specification. The SDK default is 60s; 15s is what the dashboards in this
/// cluster already assume, because a minute of granularity turns a one-minute
/// burst into a single point.
fn export_interval() -> Duration {
    env::var("OTEL_METRIC_EXPORT_INTERVAL")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(15))
}

/// `OTEL_TRACES_SAMPLER` / `OTEL_TRACES_SAMPLER_ARG`, per the OTel
/// environment specification.
///
/// Built explicitly rather than left to the SDK: `SdkTracerProvider` does not
/// read these variables on its own, so a deployment that set
/// `OTEL_TRACES_SAMPLER=traceidratio` would get head-sampling it asked for,
/// did not receive, and had no way to notice. An unrecognised value falls
/// back to the default rather than refusing to start -- a typo in a sampler
/// name is not a reason to take the server down.
fn sampler_from_env() -> opentelemetry_sdk::trace::Sampler {
    use opentelemetry_sdk::trace::Sampler;

    let ratio = || {
        env::var("OTEL_TRACES_SAMPLER_ARG")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|r| (0.0..=1.0).contains(r))
            .unwrap_or(1.0)
    };

    match env::var("OTEL_TRACES_SAMPLER")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "always_on" => Sampler::AlwaysOn,
        "always_off" => Sampler::AlwaysOff,
        "traceidratio" => Sampler::TraceIdRatioBased(ratio()),
        "parentbased_always_off" => Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
        "parentbased_traceidratio" => {
            Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio())))
        }
        // "", "parentbased_always_on", or anything unrecognised.
        _ => Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
    }
}
