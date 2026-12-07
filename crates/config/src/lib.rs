mod profile;
mod telemetry;

pub use profile::{
  InvalidPowerProfile,
  PowerProfile,
};
pub use telemetry::{
  CpuLog,
  HISTORY_SAMPLE_LIMIT,
  MAX_POLL_INTERVAL_SECONDS,
};

pub mod verify;

mod eval;
mod rule;
pub use rule::EvaluatedRule;

#[cfg(test)] mod default_rules_tests;
#[cfg(test)] mod eval_tests;
#[cfg(test)] mod is_equal_tests;
#[cfg(test)] mod test_support;

#[cfg(feature = "metrics")] use std::net::IpAddr;
use std::{
  collections::{
    HashMap,
    HashSet,
    VecDeque,
  },
  fs as stdfs,
  hash::Hash,
  mem,
  path::Path,
  sync::Arc,
  time::Instant,
};

use misstep::{
  OptionExt as _,
  ResultExt as _,
  bail,
};
use serde::{
  Deserialize,
  Serialize,
};
use toml::de::Error as TomlError;
use watt_platform::{
  audio,
  cpu,
  disk,
  fs,
  gpu,
  power_supply,
  uncore,
  usb,
  vm,
};

type CpuDeltas = HashMap<Arc<cpu::Cpu>, cpu::Delta>;
type CpuEvalResult = misstep::Result<(CpuDeltas, cpu::GlobalDelta)>;
type PowerSupplyDeltas =
  HashMap<Arc<power_supply::PowerSupply>, power_supply::Delta>;
type PowerSupplyEvalResult =
  misstep::Result<(PowerSupplyDeltas, Option<String>)>;
type UncoreDeltas = HashMap<Arc<uncore::Uncore>, uncore::Delta>;
type DiskDeltas = HashMap<Arc<disk::Disk>, disk::Delta>;
type UsbDeltas = HashMap<Arc<usb::UsbDevice>, usb::Delta>;
type GpuDeltas = HashMap<Arc<gpu::Gpu>, gpu::Delta>;

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
  *value == T::default()
}

/// Find a power supply entry by name, excluding peripheral batteries.
fn find_battery<'a>(
  power_supplies: &'a HashSet<Arc<power_supply::PowerSupply>>,
  name: &str,
) -> Option<&'a power_supply::PowerSupply> {
  power_supplies
    .iter()
    .find(|ps| {
      ps.name == name && ps.type_ == "Battery" && !ps.is_from_peripheral
    })
    .map(|arc| arc.as_ref())
}

/// Find all non-peripheral battery power supplies.
pub fn find_batteries(
  power_supplies: &HashSet<Arc<power_supply::PowerSupply>>,
) -> Vec<&power_supply::PowerSupply> {
  // XXX: this repetition could be avoided if we extract the filter into
  // something like is_battery() also at the module level but I don't think
  // it's actually worth creating a function for.
  power_supplies
    .iter()
    .filter(|ps| ps.type_ == "Battery" && !ps.is_from_peripheral)
    .map(|arc| arc.as_ref())
    .collect()
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Default, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct CpusDelta {
  /// The CPUs to apply the changes to. When unspecified, will be applied to
  /// all CPUs.
  ///
  /// Type: `Vec<u32>`.
  #[serde(rename = "for", skip_serializing_if = "is_default")]
  pub for_: Option<Expression>,

  /// Set the CPU governor.
  ///
  /// Type: `String`.
  #[serde(skip_serializing_if = "is_default")]
  pub governor: Option<Expression>,

  /// Set CPU Energy Performance Preference (EPP).
  ///
  /// Type: `String`.
  #[serde(skip_serializing_if = "is_default")]
  pub energy_performance_preference: Option<Expression>,
  /// Set CPU Energy Performance Bias (EPB).
  ///
  /// Type: `String`.
  #[serde(skip_serializing_if = "is_default")]
  pub energy_perf_bias:              Option<Expression>,

  /// Set minimum CPU frequency in MHz.
  ///
  /// Type: positive number, in MHz with kHz precision.
  #[serde(skip_serializing_if = "is_default")]
  pub frequency_mhz_minimum: Option<Expression>,
  /// Set maximum CPU frequency in MHz.
  ///
  /// Type: positive number, in MHz with kHz precision.
  #[serde(skip_serializing_if = "is_default")]
  pub frequency_mhz_maximum: Option<Expression>,

  /// Set turbo boost behaviour. Has to be for all CPUs.
  ///
  /// Type: `bool`.
  #[serde(skip_serializing_if = "is_default")]
  pub turbo: Option<Expression>,

  /// Set Intel P-State minimum performance as a percentage.
  ///
  /// Type: `u8`.
  #[serde(skip_serializing_if = "is_default")]
  pub pstate_min_performance_percent: Option<Expression>,

  /// Set Intel P-State maximum performance as a percentage.
  ///
  /// Type: `u8`.
  #[serde(skip_serializing_if = "is_default")]
  pub pstate_max_performance_percent: Option<Expression>,

  /// Set the system-wide PM QoS DMA latency request in microseconds.
  ///
  /// Type: `i32`.
  #[serde(skip_serializing_if = "is_default")]
  pub dma_latency_us: Option<Expression>,

  /// Set per-CPU PM QoS resume latency in microseconds, or `n/a`.
  ///
  /// Type: `u32 | String`.
  #[serde(skip_serializing_if = "is_default")]
  pub pm_qos_resume_latency_us: Option<Expression>,
}

impl CpusDelta {
  pub fn eval(&self, state: &EvalState<'_, '_>) -> CpuEvalResult {
    let cpus = self.selected_cpus(state)?;
    let mut deltas = HashMap::with_capacity(cpus.len());
    for cpu in cpus {
      let delta = self.eval_cpu(&state.in_context(EvalContext::Cpu(&cpu)))?;
      Self::resolve_policy(&mut deltas, &cpu, &delta, state);
    }
    Ok((deltas, self.eval_global(state)?))
  }

  fn resolve_policy(
    deltas: &mut CpuDeltas,
    selected: &Arc<cpu::Cpu>,
    delta: &cpu::Delta,
    state: &EvalState<'_, '_>,
  ) {
    let local = deltas.entry(Arc::clone(selected)).or_default();
    *local = mem::take(local).or(&delta.cpu_settings());
    let shared = delta.policy_settings();
    for cpu in state.cpus {
      let same_policy = selected
        .policy
        .as_ref()
        .zip(cpu.policy.as_ref())
        .is_some_and(|(selected, candidate)| selected.path == candidate.path);
      if cpu.number == selected.number || same_policy {
        let resolved = deltas.entry(Arc::clone(cpu)).or_default();
        *resolved = mem::take(resolved).or(&shared);
      }
    }
  }

  fn selected_cpus(
    &self,
    state: &EvalState<'_, '_>,
  ) -> misstep::Result<Vec<Arc<cpu::Cpu>>> {
    let mut cpus: Vec<_> = match &self.for_ {
      Some(expression) => {
        let numbers = expression
          .eval(state)?
          .context("`cpu.for` resolved to undefined")?
          .try_into_list()
          .context("`cpu.for` was not a list")?
          .into_iter()
          .map(Self::cpu_number)
          .collect::<misstep::Result<HashSet<_>>>()?;
        state
          .cpus
          .iter()
          .filter(|cpu| numbers.contains(&cpu.number))
          .cloned()
          .collect()
      },
      None => state.cpus.iter().cloned().collect(),
    };
    cpus.sort_by_key(|cpu| cpu.number);
    Ok(cpus)
  }

  fn cpu_number(expression: Expression) -> misstep::Result<u32> {
    let number = expression
      .try_into_number()
      .context("`cpu.for` item was not a number")?;
    if number.fract() != 0.0 || !(0.0..=f64::from(u32::MAX)).contains(&number) {
      bail!("invalid CPU in `cpu.for`: {number}");
    }
    Ok(number as u32)
  }

  fn eval_cpu(&self, state: &EvalState<'_, '_>) -> misstep::Result<cpu::Delta> {
    Ok(cpu::Delta {
      governor:                      state.eval_setting(
        &self.governor,
        "cpu.governor",
        eval_string,
      )?,
      energy_performance_preference: state.eval_setting(
        &self.energy_performance_preference,
        "cpu.energy-performance-preference",
        eval_epp,
      )?,
      energy_perf_bias:              state.eval_setting(
        &self.energy_perf_bias,
        "cpu.energy-perf-bias",
        eval_string,
      )?,
      frequency_minimum:             state.eval_setting(
        &self.frequency_mhz_minimum,
        "cpu.frequency-mhz-minimum",
        eval_frequency,
      )?,
      frequency_maximum:             state.eval_setting(
        &self.frequency_mhz_maximum,
        "cpu.frequency-mhz-maximum",
        eval_frequency,
      )?,
      pm_qos_resume_latency_us:      state
        .setting_opt(self.eval_resume_latency(state)?),
    })
  }

  fn eval_resume_latency(
    &self,
    state: &EvalState<'_, '_>,
  ) -> misstep::Result<Option<String>> {
    eval_with(&self.pm_qos_resume_latency_us, state, |value| {
      match value {
        Expression::String(value) if value == "n/a" => Ok(value),
        value => {
          let value = value.try_into_number().context(
            "`cpu.pm-qos-resume-latency-us` was not a number or \"n/a\"",
          )?;
          unsigned_integer(value)
            .context("invalid `cpu.pm-qos-resume-latency-us`")
            .map(|value| value.to_string())
        },
      }
    })
  }

  fn eval_global(
    &self,
    state: &EvalState<'_, '_>,
  ) -> misstep::Result<cpu::GlobalDelta> {
    Ok(cpu::GlobalDelta {
      turbo:                          state.eval_setting(
        &self.turbo,
        "cpu.turbo",
        eval_bool,
      )?,
      pstate_min_performance_percent: state.eval_setting(
        &self.pstate_min_performance_percent,
        "cpu.pstate-min-performance-percent",
        eval_percent,
      )?,
      pstate_max_performance_percent: state.eval_setting(
        &self.pstate_max_performance_percent,
        "cpu.pstate-max-performance-percent",
        eval_percent,
      )?,
      dma_latency_us:                 eval_i32(
        &self.dma_latency_us,
        state,
        "cpu.dma-latency-us",
      )?,
    })
  }
}

fn select_devices<'a, D>(
  selector: Option<&Expression>,
  state: &EvalState<'_, '_>,
  field: &str,
  devices: &'a HashSet<Arc<D>>,
  name: fn(&D) -> &str,
) -> misstep::Result<impl Iterator<Item = &'a Arc<D>> + use<'a, D>> {
  let names = if let Some(selector) = selector {
    let names = selector
      .eval(state)?
      .with_context(|| format!("`{field}` resolved to undefined"))?
      .try_into_list()
      .with_context(|| format!("`{field}` was not a list"))?;
    Some(
      names
        .into_iter()
        .map(|name| {
          name
            .try_into_string()
            .with_context(|| format!("`{field}` item was not a string"))
        })
        .collect::<misstep::Result<HashSet<_>>>()?,
    )
  } else {
    None
  };
  Ok(devices.iter().filter(move |device| {
    names
      .as_ref()
      .is_none_or(|names| names.contains(name(device)))
  }))
}

fn eval_devices<D: Eq + Hash, T>(
  selector: Option<&Expression>,
  state: &EvalState<'_, '_>,
  field: &str,
  devices: &HashSet<Arc<D>>,
  name: fn(&D) -> &str,
  mut make: impl FnMut(&D) -> misstep::Result<T>,
) -> misstep::Result<HashMap<Arc<D>, T>> {
  select_devices(selector, state, field, devices, name)?
    .map(|device| Ok((Arc::clone(device), make(device)?)))
    .collect()
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Default, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct UncoresDelta {
  /// The uncore devices to apply the changes to. When unspecified, will be
  /// applied to all uncore devices.
  ///
  /// Type: `Vec<String>`.
  #[serde(rename = "for", skip_serializing_if = "is_default")]
  pub for_: Option<Expression>,

  /// Set minimum uncore frequency in kHz.
  ///
  /// Type: `u64`.
  #[serde(skip_serializing_if = "is_default")]
  pub frequency_khz_minimum: Option<Expression>,

  /// Set maximum uncore frequency in kHz.
  ///
  /// Type: `u64`.
  #[serde(skip_serializing_if = "is_default")]
  pub frequency_khz_maximum: Option<Expression>,
}

impl UncoresDelta {
  pub fn eval(
    &self,
    state: &EvalState<'_, '_>,
  ) -> misstep::Result<UncoreDeltas> {
    log::debug!("evaluating uncore deltas...");
    eval_devices(
      self.for_.as_ref(),
      state,
      "uncore.for",
      state.uncores,
      |uncore| &uncore.name,
      |_| {
        Ok(uncore::Delta {
          frequency_khz_minimum: state.eval_setting(
            &self.frequency_khz_minimum,
            "uncore.frequency-khz-minimum",
            eval_u64,
          )?,
          frequency_khz_maximum: state.eval_setting(
            &self.frequency_khz_maximum,
            "uncore.frequency-khz-maximum",
            eval_u64,
          )?,
        })
      },
    )
  }
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Default, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct VmDelta {
  #[serde(skip_serializing_if = "is_default")]
  pub dirty_bytes:                 Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub dirty_ratio:                 Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub dirty_background_bytes:      Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub dirty_background_ratio:      Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub transparent_hugepages:       Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub transparent_hugepage_defrag: Option<Expression>,
}

impl VmDelta {
  pub fn eval(&self, state: &EvalState<'_, '_>) -> misstep::Result<vm::Delta> {
    let delta = vm::Delta {
      dirty_bytes:                 state.eval_setting(
        &self.dirty_bytes,
        "vm.dirty-bytes",
        eval_u64,
      )?,
      dirty_ratio:                 state.eval_setting(
        &self.dirty_ratio,
        "vm.dirty-ratio",
        eval_percent,
      )?,
      dirty_background_bytes:      state.eval_setting(
        &self.dirty_background_bytes,
        "vm.dirty-background-bytes",
        eval_u64,
      )?,
      dirty_background_ratio:      state.eval_setting(
        &self.dirty_background_ratio,
        "vm.dirty-background-ratio",
        eval_percent,
      )?,
      transparent_hugepages:       state.eval_setting(
        &self.transparent_hugepages,
        "vm.transparent-hugepages",
        eval_string,
      )?,
      transparent_hugepage_defrag: state.eval_setting(
        &self.transparent_hugepage_defrag,
        "vm.transparent-hugepage-defrag",
        eval_string,
      )?,
    };

    delta.validate()?;
    Ok(delta)
  }
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Default, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct DisksDelta {
  #[serde(rename = "for", skip_serializing_if = "is_default")]
  pub for_:          Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub scheduler:     Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub readahead_kib: Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub apm:           Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub spindown:      Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub alpm:          Option<Expression>,
}

impl DisksDelta {
  pub fn eval(
    &self,
    state: &EvalState<'_, '_>,
  ) -> misstep::Result<(DiskDeltas, disk::GlobalDelta)> {
    let apm = eval_u8(&self.apm, state, "disk.apm")?;
    let spindown = eval_u8(&self.spindown, state, "disk.spindown")?;
    let deltas = eval_devices(
      self.for_.as_ref(),
      state,
      "disk.for",
      state.disks,
      |disk| &disk.name,
      |_| {
        Ok(disk::Delta {
          scheduler:     state.eval_setting(
            &self.scheduler,
            "disk.scheduler",
            eval_string,
          )?,
          readahead_kib: state.eval_setting(
            &self.readahead_kib,
            "disk.readahead-kib",
            eval_u64,
          )?,
          apm:           state.setting_opt(apm),
          spindown:      state.setting_opt(spindown),
        })
      },
    )?;

    Ok((deltas, disk::GlobalDelta {
      alpm: state.eval_setting(&self.alpm, "disk.alpm", eval_string)?,
    }))
  }
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Default, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct UsbsDelta {
  #[serde(rename = "for", skip_serializing_if = "is_default")]
  pub for_:                      Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub autosuspend:               Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub autosuspend_delay_seconds: Option<Expression>,
}

impl UsbsDelta {
  pub fn eval(&self, state: &EvalState<'_, '_>) -> misstep::Result<UsbDeltas> {
    let delay_ms = eval_u64(
      &self.autosuspend_delay_seconds,
      state,
      "usb.autosuspend-delay-seconds",
    )?
    .map(|seconds| {
      usb_autosuspend_delay_ms(seconds).context(
        "`usb.autosuspend-delay-seconds` is too large to convert to \
         milliseconds",
      )
    })
    .transpose()?;
    eval_devices(
      self.for_.as_ref(),
      state,
      "usb.for",
      state.usb_devices,
      |device| &device.name,
      |_| {
        Ok(usb::Delta {
          autosuspend:          state.eval_setting(
            &self.autosuspend,
            "usb.autosuspend",
            eval_bool,
          )?,
          autosuspend_delay_ms: state.setting_opt(delay_ms),
        })
      },
    )
  }
}

const MILLIS_PER_SECOND: u64 = 1_000;

fn usb_autosuspend_delay_ms(seconds: u64) -> Option<u64> {
  seconds.checked_mul(MILLIS_PER_SECOND)
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Default, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct AudioDelta {
  #[serde(skip_serializing_if = "is_default")]
  pub timeout_seconds:  Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub reset_controller: Option<Expression>,
}

impl AudioDelta {
  pub fn eval(
    &self,
    state: &EvalState<'_, '_>,
  ) -> misstep::Result<audio::Delta> {
    Ok(audio::Delta {
      timeout_seconds:  state.eval_setting(
        &self.timeout_seconds,
        "audio.timeout-seconds",
        eval_u64,
      )?,
      reset_controller: state.eval_setting(
        &self.reset_controller,
        "audio.reset-controller",
        eval_bool,
      )?,
    })
  }
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Default, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct GpusDelta {
  #[serde(rename = "for", skip_serializing_if = "is_default")]
  pub for_:                Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub panel_power_savings: Option<Expression>,
  #[serde(skip_serializing_if = "is_default")]
  pub radeon_powersave:    Option<Expression>,
}

impl GpusDelta {
  pub fn eval(&self, state: &EvalState<'_, '_>) -> misstep::Result<GpuDeltas> {
    let panel_power_savings = eval_percent(
      &self.panel_power_savings,
      state,
      "gpu.panel-power-savings",
    )?
    .map(|value| {
      panel_power_savings(u64::from(value)).with_context(|| {
        format!(
          "`gpu.panel-power-savings` must be between 0 and \
           {MAX_PANEL_POWER_SAVINGS}, got {value}"
        )
      })
    })
    .transpose()?;
    eval_devices(
      self.for_.as_ref(),
      state,
      "gpu.for",
      state.gpus,
      |gpu| &gpu.name,
      |_| {
        Ok(gpu::Delta {
          panel_power_savings: state.setting_opt(panel_power_savings),
          radeon_powersave:    state.eval_setting(
            &self.radeon_powersave,
            "gpu.radeon-powersave",
            eval_string,
          )?,
        })
      },
    )
  }
}

const MAX_PANEL_POWER_SAVINGS: u8 = 4;

fn panel_power_savings(value: u64) -> Option<u8> {
  (value <= u64::from(MAX_PANEL_POWER_SAVINGS)).then_some(value as u8)
}

fn eval_with<T>(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  convert: impl FnOnce(Expression) -> misstep::Result<T>,
) -> misstep::Result<Option<T>> {
  let Some(expression) = expression else {
    return Ok(None);
  };
  expression.eval(state)?.map(convert).transpose()
}

fn eval_frequency(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<cpu::frequency::Frequency>> {
  eval_number(expression, state, name)?
    .map(|value| {
      cpu::frequency::Frequency::from_mhz(value)
        .with_context(|| format!("invalid `{name}`"))
    })
    .transpose()
}

fn eval_i32(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<i32>> {
  eval_u64(expression, state, name)?
    .map(|value| {
      i32::try_from(value).ok().with_context(|| {
        format!("invalid `{name}`: {value}; maximum is {}", i32::MAX)
      })
    })
    .transpose()
}

fn eval_u8(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<u8>> {
  eval_u64(expression, state, name)?
    .map(|value| {
      u8::try_from(value)
        .ok()
        .with_context(|| format!("invalid `{name}`: {value}"))
    })
    .transpose()
}

fn eval_u64(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<u64>> {
  eval_number(expression, state, name)?
    .map(|value| {
      unsigned_integer(value).with_context(|| format!("invalid `{name}`"))
    })
    .transpose()
}

fn eval_number(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<f64>> {
  eval_with(expression, state, |value| {
    value
      .try_into_number()
      .with_context(|| format!("`{name}` was not a number"))
  })
}

fn unsigned_integer(value: f64) -> misstep::Result<u64> {
  if value.fract() != 0.0 || !(0.0..u64::MAX as f64).contains(&value) {
    bail!("value is not a representable unsigned integer: {value}");
  }
  Ok(value as u64)
}

fn eval_string(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<String>> {
  eval_with(expression, state, |value| {
    value
      .try_into_string()
      .with_context(|| format!("`{name}` was not a string"))
  })
}

fn eval_epp(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<String>> {
  eval_with(expression, state, |value| {
    match value {
      Expression::String(value) => Ok(value),
      Expression::Number(value) => {
        numeric_epp(value)
          .with_context(|| format!("invalid `{name}`: {NUMERIC_EPP_ERROR}"))
          .map(|value| value.to_string())
      },
      _ => bail!("`{name}` was not a string or numeric EPP value"),
    }
  })
}

const NUMERIC_EPP_ERROR: &str = "numeric EPP must be an integer from 0 to 255";

fn numeric_epp(value: f64) -> Option<u8> {
  (value.fract() == 0.0 && (0.0..=f64::from(u8::MAX)).contains(&value))
    .then_some(value as u8)
}

fn eval_bool(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<bool>> {
  eval_with(expression, state, |value| {
    value
      .try_into_boolean()
      .with_context(|| format!("`{name}` was not a boolean"))
  })
}

fn eval_percent(
  expression: &Option<Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<u8>> {
  eval_with(expression, state, |value| {
    value
      .try_into_number()
      .and_then(percentage)
      .with_context(|| format!("invalid `{name}`"))
  })
}

fn percentage(value: f64) -> misstep::Result<u8> {
  if value.fract() != 0.0 || !(0.0..=100.0).contains(&value) {
    bail!("percentage must be an integer between 0 and 100, got {value}");
  }
  Ok(value as u8)
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Default, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct PowersDelta {
  /// The power supplies to apply the changes to. When unspecified, will be
  /// applied to all power supplies.
  ///
  /// Type: `Vec<String>`.
  #[serde(rename = "for", skip_serializing_if = "is_default")]
  pub for_: Option<Expression>,

  /// Set the percentage that the power supply has to drop under for charging
  /// to start. Short form: --charge-start.
  ///
  /// Type: `u8`.
  #[serde(skip_serializing_if = "is_default")]
  pub charge_threshold_start: Option<Expression>,

  /// Set the percentage where charging will stop. Short form: --charge-end.
  ///
  /// Type: `u8`.
  #[serde(skip_serializing_if = "is_default")]
  pub charge_threshold_end: Option<Expression>,

  /// Set ACPI platform profile. Has to be for all power supplies.
  ///
  /// Type: `String`.
  #[serde(skip_serializing_if = "is_default")]
  pub platform_profile: Option<Expression>,
}

impl PowersDelta {
  pub fn eval(&self, state: &EvalState<'_, '_>) -> PowerSupplyEvalResult {
    log::debug!("evaluating power supply deltas...");
    let deltas = eval_devices(
      self.for_.as_ref(),
      state,
      "power.for",
      state.power_supplies,
      |supply| &supply.name,
      |power_supply| {
        let state = state.in_context(EvalContext::PowerSupply(power_supply));
        Ok(power_supply::Delta {
          charge_threshold_start: state.setting_opt(
            eval_number(
              &self.charge_threshold_start,
              &state,
              "power.charge-threshold-start",
            )?
            .map(|value| value / 100.0),
          ),
          charge_threshold_end:   state.setting_opt(
            eval_number(
              &self.charge_threshold_end,
              &state,
              "power.charge-threshold-end",
            )?
            .map(|value| value / 100.0),
          ),
        })
      },
    )?;

    let platform_profile =
      eval_string(&self.platform_profile, state, "power.platform-profile")?;

    Ok((deltas, platform_profile))
  }
}

mod expression {
  macro_rules! named {
    ($variant:ident => $value:literal) => {
      pub mod $variant {
        pub fn serialize<S: serde::Serializer>(
          serializer: S,
        ) -> Result<S::Ok, S::Error> {
          serializer.serialize_str($value)
        }

        pub fn deserialize<'de, D: serde::Deserializer<'de>>(
          deserializer: D,
        ) -> Result<(), D::Error> {
          struct Visitor;

          impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ();

            fn expecting(
              &self,
              writer: &mut std::fmt::Formatter,
            ) -> std::fmt::Result {
              writer.write_str(concat!("\"", $value, "\""))
            }

            fn visit_str<E: serde::de::Error>(
              self,
              value: &str,
            ) -> Result<Self::Value, E> {
              if value != $value {
                return Err(E::invalid_value(
                  serde::de::Unexpected::Str(value),
                  &self,
                ));
              }

              Ok(())
            }
          }

          deserializer.deserialize_str(Visitor)
        }
      }
    };
  }

  named!(frequency_available => "?frequency-available");
  named!(turbo_available => "?turbo-available");

  named!(cpu_usage => "%cpu-usage");
  named!(cpu_usage_volatility => "$cpu-usage-volatility");
  named!(cpu_temperature => "$cpu-temperature");
  named!(cpu_temperature_volatility => "$cpu-temperature-volatility");
  named!(cpu_idle_seconds => "$cpu-idle-seconds");
  named!(cpu_frequency_maximum => "$cpu-frequency-maximum");
  named!(cpu_frequency_minimum => "$cpu-frequency-minimum");

  named!(cpu_scaling_maximum => "$cpu-scaling-maximum");

  named!(cpu_core_count => "%cpu-core-count");

  named!(lid_closed => "?lid-closed");
  named!(virtual_machine => "?virtual-machine");

  named!(hour_of_day => "$hour-of-day");

  named!(power_supply_charge => "%power-supply-charge");
  named!(power_supply_discharge_rate => "%power-supply-discharge-rate");

  named!(battery_cycles => "$battery-cycles");
  named!(battery_health => "%battery-health");

  named!(discharging => "?discharging");
  named!(power_profile_preference => "$power-profile-preference");
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Debug, Clone, PartialEq,
)]
#[serde(untagged)]
#[must_use]
pub enum Expression {
  IsGovernorAvailable {
    #[serde(rename = "is-governor-available")]
    value: Box<Expression>,
  },
  IsEnergyPerformancePreferenceAvailable {
    #[serde(rename = "is-energy-performance-preference-available")]
    value: Box<Expression>,
  },
  IsEnergyPerfBiasAvailable {
    #[serde(rename = "is-energy-perf-bias-available")]
    value: Box<Expression>,
  },
  IsPlatformProfileAvailable {
    #[serde(rename = "is-platform-profile-available")]
    value: Box<Expression>,
  },
  IsChassisType {
    #[serde(rename = "is-chassis-type")]
    value: Box<Expression>,
  },

  FirstAvailableGovernor {
    #[serde(rename = "first-available-governor")]
    values: Vec<Expression>,
  },
  FirstAvailableEnergyPerformancePreference {
    #[serde(rename = "first-available-energy-performance-preference")]
    values: Vec<Expression>,
  },
  FirstAvailableEnergyPerfBias {
    #[serde(rename = "first-available-energy-perf-bias")]
    values: Vec<Expression>,
  },
  FirstAvailablePlatformProfile {
    #[serde(rename = "first-available-platform-profile")]
    values: Vec<Expression>,
  },

  IsDriverLoaded {
    #[serde(rename = "is-driver-loaded")]
    value: Box<Expression>,
  },

  IsBatteryAvailable {
    #[serde(rename = "is-battery-available")]
    value: Box<Expression>,
  },

  #[serde(with = "expression::frequency_available")]
  #[schemars(with = "String")]
  FrequencyAvailable,

  #[serde(with = "expression::turbo_available")]
  #[schemars(with = "String")]
  TurboAvailable,

  #[serde(with = "expression::cpu_usage")]
  #[schemars(with = "String")]
  CpuUsage,

  #[serde(with = "expression::cpu_usage_volatility")]
  #[schemars(with = "String")]
  CpuUsageVolatility,

  CpuUsageSince {
    #[serde(rename = "cpu-usage-since")]
    duration: Box<Expression>,
  },

  #[serde(with = "expression::cpu_temperature")]
  #[schemars(with = "String")]
  CpuTemperature,

  #[serde(with = "expression::cpu_temperature_volatility")]
  #[schemars(with = "String")]
  CpuTemperatureVolatility,

  #[serde(with = "expression::cpu_idle_seconds")]
  #[schemars(with = "String")]
  CpuIdleSeconds,

  #[serde(with = "expression::cpu_frequency_maximum")]
  #[schemars(with = "String")]
  CpuFrequencyMaximum,

  #[serde(with = "expression::cpu_frequency_minimum")]
  #[schemars(with = "String")]
  CpuFrequencyMinimum,

  #[serde(with = "expression::cpu_scaling_maximum")]
  #[schemars(with = "String")]
  CpuScalingMaximum,

  #[serde(with = "expression::cpu_core_count")]
  #[schemars(with = "String")]
  CpuCoreCount,

  LoadAverageSince {
    #[serde(rename = "load-average-since")]
    duration: Box<Expression>,
  },

  #[serde(with = "expression::lid_closed")]
  #[schemars(with = "String")]
  LidClosed,

  #[serde(with = "expression::virtual_machine")]
  #[schemars(with = "String")]
  VirtualMachine,

  #[serde(with = "expression::hour_of_day")]
  #[schemars(with = "String")]
  HourOfDay,

  #[serde(with = "expression::power_supply_charge")]
  #[schemars(with = "String")]
  PowerSupplyCharge,

  #[serde(with = "expression::power_supply_discharge_rate")]
  #[schemars(with = "String")]
  PowerSupplyDischargeRate,

  #[serde(with = "expression::battery_cycles")]
  #[schemars(with = "String")]
  BatteryCycles,

  #[serde(with = "expression::battery_health")]
  #[schemars(with = "String")]
  BatteryHealth,

  BatteryCyclesFor {
    #[serde(rename = "battery-cycles-for")]
    name: String,
  },

  BatteryHealthFor {
    #[serde(rename = "battery-health-for")]
    name: String,
  },

  #[serde(with = "expression::discharging")]
  #[schemars(with = "String")]
  Discharging,

  #[serde(with = "expression::power_profile_preference")]
  #[schemars(with = "String")]
  PowerProfilePreference,

  Boolean(bool),

  Number(f64),

  String(String),

  List(Vec<Expression>),

  // NUMBER OPERATIONS
  Plus {
    #[serde(rename = "value")]
    a: Box<Expression>,
    #[serde(rename = "plus")]
    b: Box<Expression>,
  },
  Minus {
    #[serde(rename = "value")]
    a: Box<Expression>,
    #[serde(rename = "minus")]
    b: Box<Expression>,
  },
  Multiply {
    #[serde(rename = "value")]
    a: Box<Expression>,
    #[serde(rename = "multiply")]
    b: Box<Expression>,
  },
  Power {
    #[serde(rename = "value")]
    a: Box<Expression>,
    #[serde(rename = "power")]
    b: Box<Expression>,
  },
  Divide {
    #[serde(rename = "value")]
    a: Box<Expression>,
    #[serde(rename = "divide")]
    b: Box<Expression>,
  },

  LessThan {
    #[serde(rename = "value")]
    a: Box<Expression>,
    #[serde(rename = "is-less-than")]
    b: Box<Expression>,
  },
  MoreThan {
    #[serde(rename = "value")]
    a: Box<Expression>,
    #[serde(rename = "is-more-than")]
    b: Box<Expression>,
  },

  Minimum {
    #[serde(rename = "minimum")]
    numbers: Vec<Expression>,
  },
  Maximum {
    #[serde(rename = "maximum")]
    numbers: Vec<Expression>,
  },

  // BOOLEAN OPERATIONS
  IfElse {
    #[serde(rename = "if")]
    condition:   Box<Expression>,
    #[serde(rename = "then")]
    consequence: Box<Expression>,
    #[serde(default, rename = "else", skip_serializing_if = "is_default")]
    alternative: Option<Box<Expression>>,
  },

  IsUnset {
    #[serde(rename = "is-unset")]
    a: Box<Expression>,
  },

  And {
    #[serde(rename = "value")]
    a: Box<Expression>,
    #[serde(rename = "and")]
    b: Box<Expression>,
  },
  Or {
    #[serde(rename = "value")]
    a: Box<Expression>,
    #[serde(rename = "or")]
    b: Box<Expression>,
  },

  All {
    all: Vec<Expression>,
  },
  Any {
    any: Vec<Expression>,
  },

  Not {
    not: Box<Expression>,
  },

  // OTHER OPERATIONS
  Equal {
    #[serde(rename = "value")]
    a:      Box<Expression>,
    #[serde(rename = "is-equal")]
    b:      Box<Expression>,
    /// Numbers only: match when `value` is strictly within this distance of
    /// `is-equal`. Without it, numbers must be equal exactly and strings
    /// compare by content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    leeway: Option<Box<Expression>>,
  },
}

impl Expression {
  pub fn try_into_number(self) -> misstep::Result<f64> {
    let Self::Number(number) = self else {
      bail!("tried to cast '{self:?}' to a number, failed")
    };

    Ok(number)
  }

  pub fn try_into_boolean(self) -> misstep::Result<bool> {
    let Self::Boolean(boolean) = self else {
      bail!("tried to cast '{self:?}' to a boolean, failed")
    };

    Ok(boolean)
  }

  pub fn try_into_string(self) -> misstep::Result<String> {
    let Self::String(string) = self else {
      bail!("tried to cast '{self:?}' to a string, failed")
    };

    Ok(string)
  }

  pub fn try_into_list(self) -> misstep::Result<Vec<Expression>> {
    let Self::List(list) = self else {
      bail!("tried to cast '{self:?}' to a list, failed")
    };

    Ok(list)
  }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EvalState<'peripherals, 'context> {
  pub now: Instant,

  pub frequency_available: bool,
  pub turbo_available:     bool,

  pub cpu_usage:                  f64,
  pub cpu_usage_volatility:       Option<f64>,
  pub cpu_temperature:            Option<f64>,
  pub cpu_temperature_volatility: Option<f64>,
  pub cpu_idle_seconds:           f64,
  pub cpu_frequency_maximum:      Option<f64>,
  pub cpu_frequency_minimum:      Option<f64>,

  pub lid_closed:      bool,
  pub virtual_machine: bool,
  pub chassis_type:    Option<&'peripherals str>,

  pub power_supply_charge:         Option<f64>,
  pub power_supply_discharge_rate: Option<f64>,

  pub battery_cycles: Option<f64>,
  pub battery_health: Option<f64>,

  pub discharging: bool,

  pub power_profile_preference: PowerProfile,

  pub context: EvalContext<'context>,
  pub rule:    Option<&'context Arc<fs::RuleOrigin>>,

  pub cpus:           &'peripherals HashSet<Arc<cpu::Cpu>>,
  pub uncores:        &'peripherals HashSet<Arc<uncore::Uncore>>,
  pub disks:          &'peripherals HashSet<Arc<disk::Disk>>,
  pub usb_devices:    &'peripherals HashSet<Arc<usb::UsbDevice>>,
  pub gpus:           &'peripherals HashSet<Arc<gpu::Gpu>>,
  pub power_supplies: &'peripherals HashSet<Arc<power_supply::PowerSupply>>,
  pub cpu_log:        &'peripherals VecDeque<CpuLog>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EvalContext<'a> {
  Cpu(&'a cpu::Cpu),
  PowerSupply(&'a power_supply::PowerSupply),
  WidestPossible,
}

impl<'peripherals, 'context> EvalState<'peripherals, 'context> {
  fn setting<T>(&self, value: T) -> fs::Setting<T> {
    let mut setting = fs::Setting::from(value);
    if let Some(rule) = self.rule {
      setting.set_rule(rule);
    }
    setting
  }

  fn setting_opt<T>(&self, value: Option<T>) -> Option<fs::Setting<T>> {
    value.map(|value| self.setting(value))
  }

  fn eval_setting<T>(
    &self,
    expression: &Option<Expression>,
    name: &str,
    eval: fn(&Option<Expression>, &Self, &str) -> misstep::Result<Option<T>>,
  ) -> misstep::Result<Option<fs::Setting<T>>> {
    Ok(self.setting_opt(eval(expression, self, name)?))
  }

  fn cpu_value_available(
    &self,
    value: &str,
    available: impl Fn(&cpu::Cpu) -> &[String],
  ) -> bool {
    let supports = |cpu: &cpu::Cpu| {
      available(cpu).iter().any(|candidate| candidate == value)
    };

    match self.context {
      EvalContext::Cpu(cpu) => supports(cpu),
      EvalContext::PowerSupply(_) => false,
      EvalContext::WidestPossible => {
        !self.cpus.is_empty() && self.cpus.iter().all(|cpu| supports(cpu))
      },
    }
  }

  pub fn in_context<'narrow>(
    &self,
    context: EvalContext<'narrow>,
  ) -> EvalState<'peripherals, 'narrow>
  where
    'context: 'narrow,
  {
    EvalState { context, ..*self }
  }
}

fn literal_true() -> Expression {
  Expression::Boolean(true)
}

fn literal_is_true(expression: &Expression) -> bool {
  expression == &literal_true()
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Rule {
  pub name:     String,
  pub priority: u16,

  #[serde(
    default = "literal_true",
    rename = "if",
    skip_serializing_if = "literal_is_true"
  )]
  pub condition: Expression,

  #[serde(default, skip_serializing_if = "is_default")]
  pub cpu:    CpusDelta,
  #[serde(default, skip_serializing_if = "is_default")]
  pub uncore: UncoresDelta,
  #[serde(default, skip_serializing_if = "is_default")]
  pub vm:     VmDelta,
  #[serde(default, skip_serializing_if = "is_default")]
  pub disk:   DisksDelta,
  #[serde(default, skip_serializing_if = "is_default")]
  pub usb:    UsbsDelta,
  #[serde(default, skip_serializing_if = "is_default")]
  pub audio:  AudioDelta,
  #[serde(default, skip_serializing_if = "is_default")]
  pub gpu:    GpusDelta,
  #[serde(default, skip_serializing_if = "is_default")]
  pub power:  PowersDelta,
}

impl Default for Rule {
  fn default() -> Self {
    Self {
      name:      String::default(),
      priority:  u16::default(),
      condition: literal_true(),
      cpu:       CpusDelta::default(),
      uncore:    UncoresDelta::default(),
      vm:        VmDelta::default(),
      disk:      DisksDelta::default(),
      usb:       UsbsDelta::default(),
      audio:     AudioDelta::default(),
      gpu:       GpusDelta::default(),
      power:     PowersDelta::default(),
    }
  }
}

#[derive(Serialize, schemars::JsonSchema, Default, Debug, Clone, PartialEq)]
#[cfg_attr(feature = "metrics", derive(Deserialize))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
#[cfg_attr(not(feature = "metrics"), non_exhaustive)]
pub struct DaemonConfig {
  pub thermal: ThermalConfig,

  #[cfg(feature = "metrics")]
  #[serde(skip_serializing_if = "Option::is_none")]
  pub metrics: Option<MetricsConfig>,

  #[serde(rename = "rule")]
  pub rules: Vec<Rule>,
}

#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Debug, Clone, PartialEq, Default,
)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ThermalConfig {
  /// Report thermal performance degradation above this Celsius threshold.
  pub degradation_threshold_celsius: Option<u16>,
}

#[cfg(feature = "metrics")]
#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Debug, Clone, PartialEq,
)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct MetricsConfig {
  pub listen_addr: IpAddr,
  pub port:        u16,
}

#[cfg(not(feature = "metrics"))]
impl<'de> Deserialize<'de> for DaemonConfig {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: serde::Deserializer<'de>,
  {
    use serde::de::{
      Error as _,
      IgnoredAny,
    };

    #[derive(Deserialize, Default)]
    #[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
    struct RawDaemonConfig {
      thermal: ThermalConfig,
      metrics: Option<IgnoredAny>,

      #[serde(rename = "rule")]
      rules: Vec<Rule>,
    }

    let raw = RawDaemonConfig::deserialize(deserializer)?;

    if raw.metrics.is_some() {
      return Err(D::Error::custom(
        "metrics config requires building watt with --features metrics",
      ));
    }

    Ok(Self {
      thermal: raw.thermal,
      rules:   raw.rules,
    })
  }
}

impl DaemonConfig {
  const DEFAULT: &str = include_str!("config.toml");
  pub fn parse(contents: &str) -> Result<Self, TomlError> {
    toml::from_str(contents)
  }

  pub fn load_from(path: Option<&Path>) -> misstep::Result<Self> {
    let contents = if let Some(path) = path {
      log::info!("loading config from '{path}'", path = path.display());

      &stdfs::read_to_string(path).with_context(|| {
        format!("failed to read config from '{path}'", path = path.display())
      })?
    } else {
      log::info!("loading default config");

      Self::DEFAULT
    };

    let mut config = Self::parse(contents).with_context(|| {
      path.map_or(
        "failed to parse builtin default config, this is a bug".to_owned(),
        |p| format!("failed to parse file at '{path}'", path = p.display()),
      )
    })?;

    verify::report(config.verify_static())?;

    // This is just for debug traces.
    if log::max_level() >= log::LevelFilter::Debug {
      if config.rules.is_sorted_by_key(|rule| rule.priority) {
        log::debug!(
          "config rules are sorted by increasing priority, not doing anything"
        );
      } else {
        log::debug!("config rules aren't sorted by priority, sorting");
      }
    }

    config.rules.sort_by_key(|rule| rule.priority);

    log::debug!("sorted {len} rules by priority", len = config.rules.len());

    log::debug!("loaded config: {config:#?}");

    Ok(config)
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::{
    test_support::with_cpu_state,
    *,
  };

  #[test]
  fn config_rejects_plural_rule_table() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    stdfs::write(&path, "[[rules]]\nname = 'power'\npriority = 1\n").unwrap();
    let error = DaemonConfig::load_from(Some(&path)).unwrap_err();
    assert!(format!("{error}").contains("unknown field `rules`"));
    stdfs::write(&path, "[[rule]]\nname = 'power'\npriority = 1\n").unwrap();
    let config = DaemonConfig::load_from(Some(&path)).unwrap();
    assert_eq!(config.rules.len(), 1);
    assert_eq!(config.rules[0].name, "power");
  }

  fn frequency_mhz(mhz: u64) -> cpu::frequency::Frequency {
    cpu::frequency::Frequency::from_mhz(mhz as f64)
      .expect("valid test frequency")
  }

  // Specific test case that would have crashed before the fix
  // Example: 5000 MHz * 0.65 = 3250.0 (no fractional part, but it's a float)
  // Example: 3333 MHz * 0.65 = 2166.45 (has fractional part)
  #[test]
  fn test_rounding() {
    let cpu = Arc::new(cpu::Cpu {
      number:              0,
      policy:              None,
      has_cpufreq:         true,
      frequency_control:   true,
      available_governors: vec![],
      governor:            None,
      frequency:           Some(frequency_mhz(3333)),
      frequency_minimum:   Some(frequency_mhz(1000)),
      frequency_maximum:   Some(frequency_mhz(3333)),
      available_epps:      vec![],
      epp:                 None,
      available_epbs:      vec![],
      epb:                 None,
      stat:                cpu::CpuStat::default(),
      previous_stat:       None,
      info:                None,
    });
    let cpus = HashSet::from([Arc::clone(&cpu)]);

    with_cpu_state(&cpus, |state| {
      let cpu_delta = CpusDelta {
        frequency_mhz_maximum: Some(Expression::Multiply {
          a: Box::new(Expression::CpuFrequencyMaximum),
          b: Box::new(Expression::Number(0.65)),
        }),
        ..CpusDelta::default()
      };

      let (deltas, _) = cpu_delta
        .eval(state)
        .expect("fractional frequency result must be accepted");
      let frequency = deltas
        .get(&cpu)
        .and_then(|delta| delta.frequency_maximum.as_ref())
        .expect("maximum frequency delta");
      assert_eq!(frequency.value.as_khz(), 2_166_450);
    });
  }

  #[test]
  fn test_volatility_expressions_with_insufficient_data() {
    with_cpu_state(&HashSet::new(), |state| {
      for expression in [
        Expression::CpuUsageVolatility,
        Expression::CpuTemperature,
        Expression::CpuTemperatureVolatility,
      ] {
        assert_eq!(expression.eval(state).unwrap(), None);
      }
    });
  }

  #[test]
  fn cpu_capabilities_require_support_across_the_scope() {
    let cpu = Arc::new(cpu::Cpu {
      number:              0,
      policy:              None,
      has_cpufreq:         true,
      frequency_control:   true,
      available_governors: vec!["powersave".to_owned(), "schedutil".to_owned()],
      governor:            None,
      frequency:           Some(frequency_mhz(3333)),
      frequency_minimum:   Some(frequency_mhz(1000)),
      frequency_maximum:   Some(frequency_mhz(3333)),
      available_epps:      vec!["balance_power".into(), "power".into()],
      epp:                 None,
      available_epbs:      vec!["balance-power".into(), "power".into()],
      epb:                 None,
      stat:                cpu::CpuStat::default(),
      previous_stat:       None,
      info:                None,
    });

    let mut other_cpu = (*cpu).clone();
    other_cpu.number = 1;
    other_cpu.available_governors = vec!["powersave".to_owned()];
    other_cpu.available_epps = vec!["power".into()];
    other_cpu.available_epbs = vec!["power".into()];
    let cpus = HashSet::from([Arc::clone(&cpu), Arc::new(other_cpu)]);

    with_cpu_state(&cpus, |state| {
      let state = state.in_context(EvalContext::Cpu(&cpu));
      let result = Expression::FirstAvailableGovernor {
        values: vec![
          Expression::String("performance".to_owned()),
          Expression::String("schedutil".to_owned()),
          Expression::String("powersave".to_owned()),
        ],
      }
      .eval(&state)
      .unwrap();

      assert_eq!(result, Some(Expression::String("schedutil".to_owned())));

      let alternatives = Expression::FirstAvailableGovernor {
        values: vec![
          Expression::String("schedutil".to_owned()),
          Expression::String("powersave".to_owned()),
        ],
      };
      let global = state.in_context(EvalContext::WidestPossible);
      for (predicate, exclusive, common) in [
        ("is-governor-available", "schedutil", "powersave"),
        (
          "is-energy-performance-preference-available",
          "balance_power",
          "power",
        ),
        ("is-energy-perf-bias-available", "balance-power", "power"),
      ] {
        let exclusive: Expression =
          toml::from_str(&format!("{predicate} = {exclusive:?}")).unwrap();
        assert_eq!(
          exclusive.eval(&state).unwrap(),
          Some(Expression::Boolean(true))
        );
        assert_eq!(
          exclusive.eval(&global).unwrap(),
          Some(Expression::Boolean(false))
        );
        let common: Expression =
          toml::from_str(&format!("{predicate} = {common:?}")).unwrap();
        assert_eq!(
          common.eval(&global).unwrap(),
          Some(Expression::Boolean(true))
        );
        assert_eq!(
          common
            .eval(&EvalState {
              cpus: &HashSet::new(),
              context: EvalContext::WidestPossible,
              ..global.clone()
            })
            .unwrap(),
          Some(Expression::Boolean(false)),
        );
      }
      assert_eq!(
        alternatives.eval(&global).unwrap(),
        Some(Expression::String("powersave".to_owned())),
      );
      let empty_cpus = HashSet::new();
      assert_eq!(
        alternatives
          .eval(&EvalState {
            cpus: &empty_cpus,
            ..global
          })
          .unwrap(),
        None,
      );

      let result = Expression::FirstAvailableGovernor {
        values: vec![
          Expression::String("performance".to_owned()),
          Expression::String("ondemand".to_owned()),
        ],
      }
      .eval(&state)
      .unwrap();

      assert_eq!(result, None);
    });
  }
}

#[cfg(test)] mod frequency_tests;
#[cfg(test)] mod usage_tests;
