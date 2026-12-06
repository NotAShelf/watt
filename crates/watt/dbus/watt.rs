use std::{
  collections::HashMap,
  sync::Arc,
};

use dbus::{
  arg::{
    Append,
    Arg,
    PropMap,
    RefArg,
  },
  nonblock::SyncConnection,
  strings::Member,
};
use dbus_crossroads::{
  Crossroads,
  IfaceBuilder,
  IfaceToken,
  MethodErr,
};
use tokio::{
  sync::{
    RwLock,
    Semaphore,
    mpsc,
    oneshot,
  },
  task::spawn_blocking,
};

use super::{
  HasState,
  auth::Caller,
  authorize_caller,
  caller_from_message,
  failed,
  invalid_args,
  limits,
  not_supported,
  ppd::{
    boxed,
    prop_map,
  },
  property_from_state,
};
use crate::{
  config::{
    DaemonConfig,
    verify::{
      Diagnostic,
      Severity,
    },
  },
  fs::AppliedSetting,
  system::DaemonState,
};

pub(crate) const PATH: &str = "/dev/notashelf/Watt";
pub(crate) const INTERFACE: &str = "dev.notashelf.Watt";
static VERIFICATION_SLOT: Semaphore = Semaphore::const_new(1);
const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const MAX_DIAGNOSTICS: usize = 4096;
const MAX_SNAPSHOT_ROWS: usize = 4096;

type DiagnosticRow = (String, String, u16, String, String);
type PolicyRow = (String, String, Vec<u32>, String);
type SettingRow = (String, String, String, String);

fn setting_row(setting: AppliedSetting) -> SettingRow {
  let verification = setting.verification().to_owned();
  (
    setting.path.display().to_string(),
    setting.requested,
    setting.observed.unwrap_or_default(),
    verification,
  )
}

fn verify_contents(
  contents: &str,
  hardware: bool,
) -> Result<Vec<Diagnostic>, MethodErr> {
  let config = DaemonConfig::parse(contents)
    .map_err(|error| invalid_args(format!("invalid configuration: {error}")))?;
  let mut diagnostics = config.verify_static();
  if hardware
    && !diagnostics
      .iter()
      .any(|diagnostic| diagnostic.severity == Severity::Error)
  {
    diagnostics.extend(config.verify_hardware().map_err(|error| {
      failed(format!("hardware verification failed: {error}"))
    })?);
  }
  if diagnostics.len() > MAX_DIAGNOSTICS {
    return Err(limits(format!(
      "verification produced more than {MAX_DIAGNOSTICS} diagnostics"
    )));
  }
  Ok(diagnostics)
}

#[derive(Clone)]
pub struct WattInterface {
  state:  Arc<RwLock<DaemonState>>,
  reload: Option<mpsc::Sender<ReloadRequest>>,
}

impl HasState for WattInterface {
  fn state(&self) -> &Arc<RwLock<DaemonState>> {
    &self.state
  }
}

pub struct ReloadRequest {
  pub response: oneshot::Sender<misstep::Result<()>>,
}

impl WattInterface {
  pub fn new(state: Arc<RwLock<DaemonState>>) -> Self {
    Self {
      state,
      reload: None,
    }
  }

  pub fn with_reload(
    state: Arc<RwLock<DaemonState>>,
    reload: mpsc::Sender<ReloadRequest>,
  ) -> Self {
    Self {
      state,
      reload: Some(reload),
    }
  }

  async fn reload(
    &self,
    connection: Arc<SyncConnection>,
    caller: Caller,
  ) -> Result<(), MethodErr> {
    let Some(reload) = &self.reload else {
      return Err(not_supported("reload is unavailable"));
    };
    authorize_caller(connection, caller, "dev.notashelf.watt.reload").await?;
    let (response, result) = oneshot::channel();
    reload
      .try_send(ReloadRequest { response })
      .map_err(|_| limits("reload is busy"))?;
    result
      .await
      .map_err(|_| failed("reload request was cancelled"))?
      .map_err(|error| failed(format!("reload failed: {error}")))
  }

  async fn verify_configuration(
    &self,
    contents: String,
    hardware: bool,
  ) -> Result<Vec<DiagnosticRow>, MethodErr> {
    if contents.len() > MAX_CONFIG_BYTES {
      return Err(limits("configuration exceeds 1 MiB"));
    }
    let permit = VERIFICATION_SLOT
      .try_acquire()
      .map_err(|_| limits("configuration verification is busy"))?;
    let diagnostics = spawn_blocking(move || {
      let _permit = permit;
      verify_contents(&contents, hardware)
    })
    .await
    .map_err(|error| {
      failed(format!("verification worker failed: {error}"))
    })??;
    Ok(
      diagnostics
        .into_iter()
        .map(|diagnostic| {
          let severity = match diagnostic.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
          };
          (
            severity.into(),
            diagnostic.rule,
            diagnostic.priority,
            diagnostic.field,
            diagnostic.message,
          )
        })
        .collect(),
    )
  }
}

fn status_map(state: &DaemonState) -> Result<PropMap, MethodErr> {
  let mut status = prop_map([
    ("profile", boxed(state.active_profile().as_str().to_owned())),
    ("is-discharging", boxed(state.is_discharging())),
    ("error-count", boxed(state.error_count() as u64)),
    (
      "performance-degraded",
      boxed(state.performance_degraded().unwrap_or_default().to_owned()),
    ),
  ]);
  if let Some(log) = state.latest_cpu_log() {
    status.insert("cpu-usage".into(), boxed(log.usage * 100.0));
    if let Some(temperature) = log.temperature {
      status.insert("cpu-temperature".into(), boxed(temperature));
    }
  }
  if let Some(delay) = state.polling_delay() {
    status.insert("polling-delay-ms".into(), boxed(delay.as_millis() as u64));
  }
  if let Some(error) = state.latest_error() {
    status.insert("latest-error".into(), boxed(error.to_owned()));
  }
  Ok(status)
}

fn cpu_policies(state: &DaemonState) -> Result<Vec<PolicyRow>, MethodErr> {
  let policies = state.cpu_policies();
  check_snapshot_bound(policies.len())?;
  Ok(
    policies
      .into_iter()
      .map(|policy| {
        (
          policy.name.clone(),
          policy.path.display().to_string(),
          policy.related_cpus.clone(),
          policy.driver.clone().unwrap_or_default(),
        )
      })
      .collect(),
  )
}

fn cpu_capabilities(state: &DaemonState) -> Result<Vec<PropMap>, MethodErr> {
  let cpus = state.cpu_capabilities();
  check_snapshot_bound(cpus.len())?;
  Ok(
    cpus
      .into_iter()
      .map(|cpu| {
        let mut values = prop_map([
          ("cpu", boxed(cpu.number)),
          ("policy", boxed(cpu.policy.unwrap_or_default())),
          ("frequency-control", boxed(cpu.frequency_control)),
          ("governors", boxed(cpu.governors)),
          ("epp-values", boxed(cpu.epps)),
          ("epb-values", boxed(cpu.epbs)),
        ]);
        if let Some(minimum) = cpu.minimum_khz {
          values.insert("min-khz".into(), boxed(minimum));
        }
        if let Some(maximum) = cpu.maximum_khz {
          values.insert("max-khz".into(), boxed(maximum));
        }
        values
      })
      .collect(),
  )
}

fn boost_capabilities(state: &DaemonState) -> Result<PropMap, MethodErr> {
  let Some(boost) = state.boost_capabilities() else {
    return Ok(PropMap::new());
  };
  let paths: Vec<_> = boost
    .paths
    .iter()
    .map(|path| path.display().to_string())
    .collect();
  Ok(prop_map([
    (
      "scope",
      boxed(if boost.global { "global" } else { "policy" }.to_owned()),
    ),
    ("control-paths", boxed(paths)),
    ("inverted", boxed(boost.inverted)),
  ]))
}

fn applied_setting_details(
  state: &DaemonState,
) -> Result<Vec<PropMap>, MethodErr> {
  let settings = state.applied_settings();
  check_snapshot_bound(settings.len())?;
  Ok(
    settings
      .into_iter()
      .map(|mut setting| {
        let cpus = state.setting_cpus(&setting.path);
        let rule = setting.rule.take();
        let (path, requested, observed, verification) = setting_row(setting);
        let mut detail = prop_map([
          ("path", boxed(path)),
          ("requested", boxed(requested)),
          ("observed", boxed(observed)),
          ("verification", boxed(verification)),
        ]);
        if let Some(rule) = rule {
          detail.insert("rule".into(), boxed(rule.name));
          detail.insert("priority".into(), boxed(rule.priority));
        }
        if !cpus.is_empty() {
          detail.insert("cpus".into(), boxed(cpus));
        }
        detail
      })
      .collect(),
  )
}

fn device_capabilities(state: &DaemonState) -> Result<Vec<PropMap>, MethodErr> {
  let devices = state.device_capabilities();
  check_snapshot_bound(devices.len())?;
  Ok(
    devices
      .iter()
      .cloned()
      .map(|device| {
        prop_map([
          ("subsystem", boxed(device.subsystem)),
          ("name", boxed(device.name)),
          ("path", boxed(device.path.display().to_string())),
          ("controls", boxed(device.controls)),
          (
            "available-values",
            boxed(
              device
                .available_values
                .into_iter()
                .collect::<HashMap<_, _>>(),
            ),
          ),
        ])
      })
      .collect(),
  )
}

fn polling_diagnostics(state: &DaemonState) -> Result<PropMap, MethodErr> {
  let diagnostics = state.polling_diagnostics().clone();
  let metrics: Vec<PropMap> = diagnostics
    .duration_metrics
    .into_iter()
    .map(|metric| {
      let mut values = prop_map([
        ("metric", boxed(metric.metric)),
        ("rule", boxed(metric.rule)),
        ("priority", boxed(metric.priority)),
        ("required-samples", boxed(metric.required_samples as u64)),
        ("sample-count", boxed(metric.sample_count as u64)),
        ("available", boxed(metric.available)),
      ]);
      if let Some(window) = metric.window_seconds {
        values.insert("window-seconds".into(), boxed(window));
      }
      values
    })
    .collect();
  Ok(prop_map([
    (
      "base-interval-seconds",
      boxed(diagnostics.base_interval_seconds),
    ),
    (
      "current-interval-seconds",
      boxed(diagnostics.current_interval_seconds),
    ),
    (
      "next-interval-seconds",
      boxed(diagnostics.next_interval_seconds),
    ),
    ("idle-factor", boxed(diagnostics.idle_factor)),
    ("volatility-factor", boxed(diagnostics.volatility_factor)),
    (
      "requested-delay-seconds",
      boxed(diagnostics.requested_delay_seconds),
    ),
    (
      "smoothed-delay-seconds",
      boxed(diagnostics.smoothed_delay_seconds),
    ),
    (
      "clamped-delay-seconds",
      boxed(diagnostics.clamped_delay_seconds),
    ),
    (
      "evaluation-elapsed-seconds",
      boxed(diagnostics.evaluation_elapsed_seconds),
    ),
    (
      "cpu-sample-count",
      boxed(diagnostics.cpu_sample_count as u64),
    ),
    (
      "temperature-sample-count",
      boxed(diagnostics.temperature_sample_count as u64),
    ),
    (
      "power-sample-count",
      boxed(diagnostics.power_sample_count as u64),
    ),
    (
      "cpu-usage-volatility-available",
      boxed(diagnostics.cpu_usage_volatility_available),
    ),
    (
      "cpu-temperature-volatility-available",
      boxed(diagnostics.cpu_temperature_volatility_available),
    ),
    (
      "power-discharge-rate-available",
      boxed(diagnostics.power_discharge_rate_available),
    ),
    (
      "volatility-required-samples",
      boxed(diagnostics.volatility_required_samples as u64),
    ),
    (
      "power-discharge-required-samples",
      boxed(diagnostics.power_discharge_required_samples as u64),
    ),
    ("duration-metrics", boxed(metrics)),
    (
      "duration-metrics-omitted",
      boxed(diagnostics.duration_metrics_omitted as u64),
    ),
  ]))
}

pub(crate) fn register(
  crossroads: &mut Crossroads,
  connection: Arc<SyncConnection>,
) -> IfaceToken<WattInterface> {
  crossroads.register(INTERFACE, move |builder| {
    builder.method_with_cr_async("Reload", (), (), {
      let connection = connection.clone();
      move |mut context, crossroads, (): ()| {
        let data = data(crossroads, context.path());
        let connection = connection.clone();
        let caller = caller_from_message(context.message());
        async move {
          let result = match caller {
            Ok(caller) => data.reload(connection, caller).await,
            Err(error) => Err(error),
          };
          context.reply(result)
        }
      }
    });
    builder.method_with_cr_async(
      "VerifyConfiguration",
      ("contents", "hardware"),
      ("diagnostics",),
      move |mut context, crossroads, (contents, hardware): (String, bool)| {
        let data = data(crossroads, context.path());
        async move {
          context.reply(
            data
              .verify_configuration(contents, hardware)
              .await
              .map(|value| (value,)),
          )
        }
      },
    );

    property_const(builder, "Version", env!("CARGO_PKG_VERSION").to_owned());
    property_const(builder, "InterfaceVersion", 1_u32);
    property_from_state(builder, "RuleCount", |s| s.rule_count() as u32);
    property_from_state(builder, "CpuCount", |s| s.cpu_count() as u32);
    property_from_state(builder, "ErrorCount", |s| s.error_count() as u32);
    property_from_state(builder, "PerformanceDegraded", |s| {
      s.performance_degraded().unwrap_or_default().to_owned()
    });
    property_from_state(builder, "LatestError", |s| {
      s.latest_error().unwrap_or_default().to_owned()
    });
    property_from_state(builder, "DegradedConditions", |s| {
      s.degraded_conditions()
        .iter()
        .map(|condition| {
          prop_map([
            ("context", boxed(condition.context.clone())),
            ("message", boxed(condition.message.clone())),
          ])
        })
        .collect::<Vec<_>>()
    });

    state_method(builder, "GetStatus", "status", status_map);
    state_method(builder, "GetCpuPolicies", "policies", cpu_policies);
    state_method(builder, "GetAppliedRules", "rules", |state| {
      let rules = state.last_applied_rules();
      check_snapshot_bound(rules.len())?;
      Ok(rules)
    });
    state_method(builder, "GetRules", "rules", |state| {
      check_snapshot_bound(state.rule_metadata().len())?;
      Ok(state.rule_metadata().to_vec())
    });
    state_method(builder, "GetCpuCapabilities", "cpus", cpu_capabilities);
    state_method(builder, "GetBoostCapabilities", "boost", boost_capabilities);
    state_method(builder, "GetRecentErrors", "errors", |state| {
      Ok(state.recent_errors())
    });
    state_method(builder, "GetAppliedSettings", "settings", |state| {
      let settings = state.applied_settings();
      check_snapshot_bound(settings.len())?;
      Ok(settings.into_iter().map(setting_row).collect::<Vec<_>>())
    });
    state_method(
      builder,
      "GetAppliedSettingDetails",
      "settings",
      applied_setting_details,
    );
    state_method(
      builder,
      "GetDeviceCapabilities",
      "devices",
      device_capabilities,
    );
    state_method(
      builder,
      "GetPollingDiagnostics",
      "diagnostics",
      polling_diagnostics,
    );
    state_method(builder, "GetConfig", "config", |state| {
      if state.config().len() > MAX_CONFIG_BYTES {
        return Err(limits("active configuration exceeds 1 MiB"));
      }
      Ok(state.config().to_owned())
    });

    builder.signal::<(), _>("AppliedRulesChanged", ());
    builder.signal::<(), _>("AppliedSettingsChanged", ());
    builder.signal::<(bool, String), _>(
      "ConfigurationReloaded",
      ("success", "message"),
    );
    builder.signal::<(), _>("CapabilitiesChanged", ());
  })
}

fn data(
  crossroads: &mut Crossroads,
  path: &dbus::Path<'static>,
) -> WattInterface {
  crossroads.data_mut::<WattInterface>(path).unwrap().clone()
}

fn state_method<T, N>(
  builder: &mut IfaceBuilder<WattInterface>,
  name: N,
  output: &'static str,
  call: fn(&DaemonState) -> Result<T, MethodErr>,
) where
  T: Arg + Append + Send + 'static,
  N: Into<Member<'static>>,
{
  builder.method_with_cr_async(
    name,
    (),
    (output,),
    move |mut context, cr, (): ()| {
      let state = data(cr, context.path()).state;
      async move {
        let value = call(&*state.read().await).map(|value| (value,));
        context.reply(value)
      }
    },
  );
}

fn property_const<T>(
  builder: &mut IfaceBuilder<WattInterface>,
  name: &str,
  value: T,
) where
  T: Arg + Append + RefArg + Clone + Send + 'static,
{
  builder
    .property::<T, _>(name)
    .get(move |_, _: &mut WattInterface| Ok(value.clone()))
    .emits_changed_const();
}

fn check_snapshot_bound(rows: usize) -> Result<(), MethodErr> {
  if rows > MAX_SNAPSHOT_ROWS {
    return Err(limits(format!("snapshot exceeds {MAX_SNAPSHOT_ROWS} rows")));
  }
  Ok(())
}
