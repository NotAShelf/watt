use std::{
  fmt::Write as _,
  net::SocketAddr,
  sync::Arc,
  thread,
};

use misstep::ResultExt as _;
use tiny_http::{
  Header,
  Method,
  Response,
  Server,
  StatusCode,
};
use tokio::sync::RwLock;

use crate::{
  config,
  profile,
  system::DaemonState,
};

pub fn start(
  config: &config::MetricsConfig,
  state: Arc<RwLock<DaemonState>>,
) -> misstep::Result<()> {
  let address = SocketAddr::new(config.listen_addr, config.port);
  let server = Server::http(address)
    .map_err(misstep::Report::from_boxed)
    .with_context(|| {
      format!("failed to bind metrics HTTP server to {address}")
    })?;

  thread::Builder::new()
    .name("watt-metrics".to_owned())
    .spawn(move || serve(server, state))
    .context("failed to spawn metrics server thread")?;

  log::info!("serving Prometheus metrics at http://{address}/metrics",);

  Ok(())
}

fn serve(server: Server, state: Arc<RwLock<DaemonState>>) {
  for request in server.incoming_requests() {
    let response =
      if request.method() == &Method::Get && request.url() == "/metrics" {
        let metrics = render_metrics(&state);
        let content_type = Header::from_bytes(
          b"Content-Type",
          b"text/plain; version=0.0.4; charset=utf-8",
        )
        .expect("static metrics content type header is valid");

        Response::from_string(metrics).with_header(content_type)
      } else {
        Response::from_string("not found\n").with_status_code(StatusCode(404))
      };

    if let Err(error) = request.respond(response) {
      log::warn!("failed to respond to metrics request: {error}");
    }
  }

  log::error!("metrics HTTP server loop exited unexpectedly");
}

fn render_metrics(state: &RwLock<DaemonState>) -> String {
  let state = state.blocking_read();
  let mut metrics = String::new();
  render_daemon_health(&mut metrics, &state);

  gauge(
    &mut metrics,
    "watt_rule_count",
    "Configured daemon rule count.",
    state.rule_count() as f64,
  );
  gauge(
    &mut metrics,
    "watt_cpu_count",
    "Detected CPU count.",
    state.cpu_count() as f64,
  );

  if let Some(cpu_log) = state.latest_cpu_log() {
    gauge(
      &mut metrics,
      "watt_cpu_usage_ratio",
      "CPU usage ratio from 0 to 1.",
      cpu_log.usage,
    );
    gauge(
      &mut metrics,
      "watt_cpu_load_average_1m",
      "One minute CPU load average.",
      cpu_log.load_average,
    );

    if let Some(temperature) = cpu_log.temperature {
      gauge(
        &mut metrics,
        "watt_cpu_temperature_celsius",
        "CPU temperature in degrees Celsius.",
        temperature,
      );
    }
  }

  gauge(
    &mut metrics,
    "watt_power_supply_discharging",
    "Whether the system is currently discharging.",
    u8::from(state.is_discharging()) as f64,
  );

  let profile_metric = "watt_active_profile";
  metric_header(
    &mut metrics,
    profile_metric,
    "Active power profile labelled by profile name.",
    "gauge",
  );

  let active_profile = state.active_profile();
  for profile in profile::PowerProfile::all() {
    let value = u8::from(profile == active_profile) as f64;
    labelled_metric(
      &mut metrics,
      profile_metric,
      "profile",
      profile.as_str(),
      value,
    );
  }

  metrics
}

fn render_daemon_health(metrics: &mut String, state: &DaemonState) {
  let polling = state.polling_diagnostics();
  for (name, help, value) in [
    (
      "watt_runtime_error_count",
      "Active runtime failure count, limited to 32.",
      state.error_count() as f64,
    ),
    (
      "watt_healthy",
      "Whether the latest evaluation has no active runtime failures.",
      u8::from(state.error_count() == 0) as f64,
    ),
    (
      "watt_poll_base_interval_seconds",
      "Power-source base polling interval.",
      polling.base_interval_seconds,
    ),
    (
      "watt_poll_current_interval_seconds",
      "Previous requested polling interval.",
      polling.current_interval_seconds,
    ),
    (
      "watt_poll_next_interval_seconds",
      "Next bounded polling interval.",
      polling.next_interval_seconds,
    ),
    (
      "watt_poll_idle_factor",
      "Idle scaling applied to the base interval.",
      polling.idle_factor,
    ),
    (
      "watt_poll_volatility_factor",
      "Volatility scaling applied to the idle-adjusted interval.",
      polling.volatility_factor,
    ),
    (
      "watt_poll_requested_delay_seconds",
      "Adaptive polling delay before smoothing.",
      polling.requested_delay_seconds,
    ),
    (
      "watt_poll_smoothed_delay_seconds",
      "Polling delay before final bounds.",
      polling.smoothed_delay_seconds,
    ),
    (
      "watt_poll_clamped_delay_seconds",
      "Adaptive polling delay after final bounds.",
      polling.clamped_delay_seconds,
    ),
    (
      "watt_evaluation_elapsed_seconds",
      "Latest scan, evaluation and application elapsed time.",
      polling.evaluation_elapsed_seconds,
    ),
    (
      "watt_cpu_sample_count",
      "Recent CPU samples used for polling diagnostics.",
      polling.cpu_sample_count as f64,
    ),
    (
      "watt_duration_metrics_available",
      "Available configured duration metric count, limited to 32.",
      polling
        .duration_metrics
        .iter()
        .filter(|metric| metric.available)
        .count() as f64,
    ),
    (
      "watt_duration_metrics_omitted",
      "Configured duration requirement occurrences omitted from the snapshot.",
      polling.duration_metrics_omitted as f64,
    ),
  ] {
    gauge(metrics, name, help, value);
  }
  let name = "watt_evaluations_total";
  metric_header(
    metrics,
    name,
    "Completed daemon evaluations including degraded evaluations.",
    "counter",
  );
  let value = state.evaluation_count() as f64;
  let _ = writeln!(metrics, "{name} {value}");
}

fn metric_header(metrics: &mut String, name: &str, help: &str, kind: &str) {
  let _ = writeln!(metrics, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

fn gauge(metrics: &mut String, name: &str, help: &str, value: f64) {
  metric_header(metrics, name, help, "gauge");
  let _ = writeln!(metrics, "{name} {value}");
}

fn labelled_metric(
  metrics: &mut String,
  name: &str,
  label: &str,
  label_value: &str,
  value: f64,
) {
  let _ = writeln!(metrics, r#"{name}{{{label}="{label_value}"}} {value}"#);
}
