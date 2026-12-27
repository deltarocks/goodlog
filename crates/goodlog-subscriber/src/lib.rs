mod log_tree;

use anyhow::Result;
use clap::Parser;
#[cfg(feature = "progress")]
use goodlog_progress::ProgressLayer;
use log_tree::TreeLayer;
use opentelemetry::trace::TracerProvider;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_exporter_env::{
	OtlpBaseSettings, OtlpLogsSettings, OtlpTracesSettings, ResolvedOtlpSettings,
};
use opentelemetry_sdk::{logs::SdkLoggerProvider, trace::SdkTracerProvider};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

#[cfg(feature = "progress")]
const PROGRESS_TARGET_DENY: &[&str] = &[
	"tokio",
	"runtime",
	"iroh::endpoint",
	"iroh::socket::transports",
	"iroh::net_report",
	"portmapper",
];

#[cfg(feature = "progress")]
const PROGRESS_SPAN_DENY: &[&str] = &[
	"actor",
	"relay-actor",
	"reportgen-actor",
	"RemoteStateActor",
	"QADv4",
	"QADv6",
	"portmapper.service",
	"pkarr_publish",
];

#[derive(Parser)]
#[clap(next_help_heading = "Telemetry")]
pub struct LogOpts {
	/// Whatever opentelemetry logging should be enabled
	#[clap(long, env = "OTEL_FLEET")]
	otel: bool,
	#[clap(flatten)]
	otlp_base: OtlpBaseSettings,
	#[clap(flatten)]
	otel_logs: OtlpLogsSettings,
	#[clap(flatten)]
	otel_traces: OtlpTracesSettings,
}

pub fn setup_logging(opts: &LogOpts) -> Result<()> {
	// TODO: Default filter should be configurable
	let filter =
		EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("noq_udp=error,info"));

	let tree = TreeLayer::new(goodlog_terminal::writer);

	let reg = tracing_subscriber::registry();

	#[cfg(feature = "tokio-console")]
	let reg = reg.with(console_subscriber::spawn());

	#[cfg(feature = "progress")]
	let progress_filter = filter.clone();

	let reg = reg.with(tree.with_filter(filter));

	#[cfg(feature = "progress")]
	let reg = reg.with(
		ProgressLayer::new()
			.with_filter(tracing_subscriber::filter::filter_fn(|meta| {
				!PROGRESS_TARGET_DENY
					.iter()
					.any(|target| meta.target().starts_with(target))
					&& !PROGRESS_SPAN_DENY.contains(&meta.name())
			}))
			.with_filter(progress_filter),
	);

	if opts.otel {
		let traces = ResolvedOtlpSettings::traces(&opts.otlp_base, &opts.otel_traces)?;
		let span_exporter = traces.span_exporter()?;
		let logs = ResolvedOtlpSettings::logs(&opts.otlp_base, &opts.otel_logs)?;
		let log_exporter = logs.log_exporter()?;

		let span_provider = SdkTracerProvider::builder()
			.with_batch_exporter(span_exporter)
			.build();
		let log_provider = SdkLoggerProvider::builder()
			.with_batch_exporter(log_exporter)
			.build();

		let logger = OpenTelemetryTracingBridge::new(&log_provider);
		let tracer = span_provider.tracer("fleet");

		reg.with(tracing_opentelemetry::layer().with_tracer(tracer))
			.with(logger)
			.init();
	} else {
		reg.init();
	}

	Ok(())
}
