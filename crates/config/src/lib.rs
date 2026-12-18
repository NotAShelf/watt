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
mod expression;
mod rule;
pub use expression::Expression;
pub use rule::EvaluatedRule;

#[cfg(test)] mod eval_tests;
#[cfg(test)] mod test_support;

#[cfg(feature = "metrics")] use std::net::IpAddr;
use std::{
  collections::{
    HashMap,
    HashSet,
    VecDeque,
  },
  fs as stdfs,
  hash::{
    BuildHasher,
    Hash,
  },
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
    .find(|ps| ps.name == name && ps.is_system_battery())
    .map(std::convert::AsRef::as_ref)
}

/// Find all non-peripheral battery power supplies.
#[must_use]
pub fn find_batteries<S: BuildHasher>(
  power_supplies: &HashSet<Arc<power_supply::PowerSupply>, S>,
) -> Vec<&power_supply::PowerSupply> {
  power_supplies
    .iter()
    .filter(|ps| ps.is_system_battery())
    .map(std::convert::AsRef::as_ref)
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

  /// Set the online state of explicitly selected logical CPUs.
  ///
  /// Type: `bool`. Requires `cpu.for`.
  #[serde(skip_serializing_if = "is_default")]
  pub online: Option<Expression>,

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

  /// Set the system-wide PM `QoS` DMA latency request in microseconds.
  ///
  /// Type: `i32`.
  #[serde(skip_serializing_if = "is_default")]
  pub dma_latency_us: Option<Expression>,

  /// Set per-CPU PM `QoS` resume latency in microseconds, or `n/a`.
  ///
  /// Type: `u32 | String`.
  #[serde(skip_serializing_if = "is_default")]
  pub pm_qos_resume_latency_us: Option<Expression>,
}

impl CpusDelta {
  /// Evaluates the settings for selected CPUs and the global CPU settings.
  ///
  /// # Errors
  ///
  /// Returns an error if `cpu.for` fails to evaluate to a list of valid CPU
  /// numbers, or if a setting fails to evaluate or yields an invalid value.
  pub fn eval(&self, state: &EvalState<'_, '_>) -> CpuEvalResult {
    self.eval_with_prior(state, None)
  }

  fn eval_with_prior(
    &self,
    state: &EvalState<'_, '_>,
    prior: Option<&CpuDeltas>,
  ) -> CpuEvalResult {
    let cpus = self.selected_cpus(state)?;
    let mut deltas = HashMap::with_capacity(cpus.len());
    for cpu in cpus {
      let scoped = state.in_context(EvalContext::Cpu(&cpu));
      let online =
        scoped.eval_setting(self.online.as_ref(), "cpu.online", eval_bool)?;

      let prior_online = prior
        .and_then(|deltas| deltas.get(&cpu))
        .and_then(|delta| delta.online.clone());
      let effective_online = fs::prefer(prior_online, &online);
      let is_offlining = effective_online.is_some_and(|online| !online.value);

      // An offline CPU has no tuning controls. An offlining CPU must not
      // contribute tuning settings; a selected surviving sibling still can.
      let mut delta = if cpu.is_offline || is_offlining {
        cpu::Delta::default()
      } else {
        self.eval_cpu_tuning(&scoped)?
      };
      delta.online = online;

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
    let selected = eval_selector(self.for_.as_ref(), state, "cpu.for")?;
    let mut cpus: Vec<_> = match selected {
      Some(items) => {
        let numbers = items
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

  #[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "The CPU number is checked to be integral and within u32 range"
  )]
  fn cpu_number(expression: Expression) -> misstep::Result<u32> {
    let number = expression
      .try_into_number()
      .context("`cpu.for` item was not a number")?;
    if number.fract() != 0.0 || !(0.0..=f64::from(u32::MAX)).contains(&number) {
      bail!("invalid CPU in `cpu.for`: {number}");
    }
    Ok(number as u32)
  }

  fn eval_cpu_tuning(
    &self,
    state: &EvalState<'_, '_>,
  ) -> misstep::Result<cpu::Delta> {
    Ok(cpu::Delta {
      online:                        None,
      governor:                      state.eval_setting(
        self.governor.as_ref(),
        "cpu.governor",
        eval_string,
      )?,
      energy_performance_preference: state.eval_setting(
        self.energy_performance_preference.as_ref(),
        "cpu.energy-performance-preference",
        eval_epp,
      )?,
      energy_perf_bias:              state.eval_setting(
        self.energy_perf_bias.as_ref(),
        "cpu.energy-perf-bias",
        eval_string,
      )?,
      frequency_minimum:             state.eval_setting(
        self.frequency_mhz_minimum.as_ref(),
        "cpu.frequency-mhz-minimum",
        eval_frequency,
      )?,
      frequency_maximum:             state.eval_setting(
        self.frequency_mhz_maximum.as_ref(),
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
    eval_with(self.pm_qos_resume_latency_us.as_ref(), state, |value| {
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
        self.turbo.as_ref(),
        "cpu.turbo",
        eval_bool,
      )?,
      pstate_min_performance_percent: state.eval_setting(
        self.pstate_min_performance_percent.as_ref(),
        "cpu.pstate-min-performance-percent",
        eval_percent,
      )?,
      pstate_max_performance_percent: state.eval_setting(
        self.pstate_max_performance_percent.as_ref(),
        "cpu.pstate-max-performance-percent",
        eval_percent,
      )?,
      dma_latency_us:                 eval_i32(
        self.dma_latency_us.as_ref(),
        state,
        "cpu.dma-latency-us",
      )?,
    })
  }
}

fn eval_selector(
  selector: Option<&Expression>,
  state: &EvalState<'_, '_>,
  field: &str,
) -> misstep::Result<Option<Vec<Expression>>> {
  let Some(selector) = selector else {
    return Ok(None);
  };
  selector
    .eval(state)?
    .with_context(|| format!("`{field}` resolved to undefined"))?
    .try_into_list()
    .with_context(|| format!("`{field}` was not a list"))
    .map(Some)
}

fn select_devices<'a, D>(
  selector: Option<&Expression>,
  state: &EvalState<'_, '_>,
  field: &str,
  devices: &'a HashSet<Arc<D>>,
  name: fn(&D) -> &str,
) -> misstep::Result<impl Iterator<Item = &'a Arc<D>> + use<'a, D>> {
  let names = if let Some(items) = eval_selector(selector, state, field)? {
    Some(
      items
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
  /// Evaluates frequency settings for the selected uncores.
  ///
  /// # Errors
  ///
  /// Returns an error if `uncore.for` fails to evaluate to a list of names,
  /// or if a frequency expression fails or yields an invalid integer.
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
            self.frequency_khz_minimum.as_ref(),
            "uncore.frequency-khz-minimum",
            eval_u64,
          )?,
          frequency_khz_maximum: state.eval_setting(
            self.frequency_khz_maximum.as_ref(),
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
  /// Evaluates the VM settings.
  ///
  /// # Errors
  ///
  /// Returns an error if a setting fails to evaluate or yields an invalid
  /// value, or if both the byte and ratio settings are set for the same
  /// dirty memory limit.
  pub fn eval(&self, state: &EvalState<'_, '_>) -> misstep::Result<vm::Delta> {
    let delta = vm::Delta {
      dirty_bytes:                 state.eval_setting(
        self.dirty_bytes.as_ref(),
        "vm.dirty-bytes",
        eval_u64,
      )?,
      dirty_ratio:                 state.eval_setting(
        self.dirty_ratio.as_ref(),
        "vm.dirty-ratio",
        eval_percent,
      )?,
      dirty_background_bytes:      state.eval_setting(
        self.dirty_background_bytes.as_ref(),
        "vm.dirty-background-bytes",
        eval_u64,
      )?,
      dirty_background_ratio:      state.eval_setting(
        self.dirty_background_ratio.as_ref(),
        "vm.dirty-background-ratio",
        eval_percent,
      )?,
      transparent_hugepages:       state.eval_setting(
        self.transparent_hugepages.as_ref(),
        "vm.transparent-hugepages",
        eval_string,
      )?,
      transparent_hugepage_defrag: state.eval_setting(
        self.transparent_hugepage_defrag.as_ref(),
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
  /// Evaluates the settings for selected disks and the global disk settings.
  ///
  /// # Errors
  ///
  /// Returns an error if `disk.for` fails to evaluate to a list of names, or
  /// if a setting fails to evaluate or yields an invalid type or number.
  pub fn eval(
    &self,
    state: &EvalState<'_, '_>,
  ) -> misstep::Result<(DiskDeltas, disk::GlobalDelta)> {
    let apm = eval_u8(self.apm.as_ref(), state, "disk.apm")?;
    let spindown = eval_u8(self.spindown.as_ref(), state, "disk.spindown")?;
    let deltas = eval_devices(
      self.for_.as_ref(),
      state,
      "disk.for",
      state.disks,
      |disk| &disk.name,
      |_| {
        Ok(disk::Delta {
          scheduler:     state.eval_setting(
            self.scheduler.as_ref(),
            "disk.scheduler",
            eval_string,
          )?,
          readahead_kib: state.eval_setting(
            self.readahead_kib.as_ref(),
            "disk.readahead-kib",
            eval_u64,
          )?,
          apm:           state.setting_opt(apm),
          spindown:      state.setting_opt(spindown),
        })
      },
    )?;

    Ok((deltas, disk::GlobalDelta {
      alpm: state.eval_setting(self.alpm.as_ref(), "disk.alpm", eval_string)?,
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
  /// Evaluates autosuspend settings for the selected USB devices.
  ///
  /// # Errors
  ///
  /// Returns an error if `usb.for` fails to evaluate to a list of names, a
  /// setting fails to evaluate or yields an invalid value, or the delay is
  /// too large to convert to milliseconds.
  pub fn eval(&self, state: &EvalState<'_, '_>) -> misstep::Result<UsbDeltas> {
    let delay_ms = eval_u64(
      self.autosuspend_delay_seconds.as_ref(),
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
            self.autosuspend.as_ref(),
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

const fn usb_autosuspend_delay_ms(seconds: u64) -> Option<u64> {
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
  /// Evaluates the audio power-saving settings.
  ///
  /// # Errors
  ///
  /// Returns an error if a setting fails to evaluate, the timeout is not a
  /// representable unsigned integer, or controller reset is not a boolean.
  pub fn eval(
    &self,
    state: &EvalState<'_, '_>,
  ) -> misstep::Result<audio::Delta> {
    Ok(audio::Delta {
      timeout_seconds:  state.eval_setting(
        self.timeout_seconds.as_ref(),
        "audio.timeout-seconds",
        eval_u64,
      )?,
      reset_controller: state.eval_setting(
        self.reset_controller.as_ref(),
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
  /// Evaluates power-saving settings for the selected GPUs.
  ///
  /// # Errors
  ///
  /// Returns an error if `gpu.for` fails to evaluate to a list of names, a
  /// setting fails to evaluate or has the wrong type, or panel power savings
  /// is not an integer from 0 through 4.
  pub fn eval(&self, state: &EvalState<'_, '_>) -> misstep::Result<GpuDeltas> {
    let panel_power_savings = eval_percent(
      self.panel_power_savings.as_ref(),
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
            self.radeon_powersave.as_ref(),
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
  u8::try_from(value)
    .ok()
    .filter(|&value| value <= MAX_PANEL_POWER_SAVINGS)
}

fn eval_with<T>(
  expression: Option<&Expression>,
  state: &EvalState<'_, '_>,
  convert: impl FnOnce(Expression) -> misstep::Result<T>,
) -> misstep::Result<Option<T>> {
  let Some(expression) = expression else {
    return Ok(None);
  };
  expression.eval(state)?.map(convert).transpose()
}

fn eval_frequency(
  expression: Option<&Expression>,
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
  expression: Option<&Expression>,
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
  expression: Option<&Expression>,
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
  expression: Option<&Expression>,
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
  expression: Option<&Expression>,
  state: &EvalState<'_, '_>,
  name: &str,
) -> misstep::Result<Option<f64>> {
  eval_with(expression, state, |value| {
    value
      .try_into_number()
      .with_context(|| format!("`{name}` was not a number"))
  })
}

#[expect(
  clippy::cast_possible_truncation,
  clippy::cast_sign_loss,
  reason = "The value is checked to be integral and within u64 range"
)]
fn unsigned_integer(value: f64) -> misstep::Result<u64> {
  #[expect(
    clippy::cast_precision_loss,
    reason = "The cast intentionally rounds up to the exclusive bound, 2^64"
  )]
  const U64_EXCLUSIVE_MAX: f64 = u64::MAX as f64;
  if value.fract() != 0.0 || !(0.0..U64_EXCLUSIVE_MAX).contains(&value) {
    bail!("value is not a representable unsigned integer: {value}");
  }
  Ok(value as u64)
}

fn eval_string(
  expression: Option<&Expression>,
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
  expression: Option<&Expression>,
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

#[expect(
  clippy::cast_possible_truncation,
  clippy::cast_sign_loss,
  reason = "Only integral values within u8 range are returned"
)]
fn numeric_epp(value: f64) -> Option<u8> {
  (value.fract() == 0.0 && (0.0..=f64::from(u8::MAX)).contains(&value))
    .then_some(value as u8)
}

fn eval_bool(
  expression: Option<&Expression>,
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
  expression: Option<&Expression>,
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

#[expect(
  clippy::cast_possible_truncation,
  clippy::cast_sign_loss,
  reason = "The percentage is checked to be an integer from 0 through 100"
)]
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
  /// Evaluates charge thresholds for the selected power supplies and the
  /// system-wide platform profile.
  ///
  /// # Errors
  ///
  /// Returns an error if `power.for` fails to evaluate to a list of names, a
  /// setting fails to evaluate, a threshold is not numeric, or the platform
  /// profile is not a string.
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
              self.charge_threshold_start.as_ref(),
              &state,
              "power.charge-threshold-start",
            )?
            .map(|value| value / 100.0),
          ),
          charge_threshold_end:   state.setting_opt(
            eval_number(
              self.charge_threshold_end.as_ref(),
              &state,
              "power.charge-threshold-end",
            )?
            .map(|value| value / 100.0),
          ),
        })
      },
    )?;

    let platform_profile = eval_string(
      self.platform_profile.as_ref(),
      state,
      "power.platform-profile",
    )?;

    Ok((deltas, platform_profile))
  }
}

#[expect(
  clippy::struct_excessive_bools,
  reason = "Each boolean is an independent input to expression evaluation"
)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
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
    expression: Option<&Expression>,
    name: &str,
    eval: fn(Option<&Expression>, &Self, &str) -> misstep::Result<Option<T>>,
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
        let mut online =
          self.cpus.iter().filter(|cpu| !cpu.is_offline).peekable();
        online.peek().is_some() && online.all(|cpu| supports(cpu))
      },
    }
  }

  #[must_use]
  pub const fn in_context<'narrow>(
    &self,
    context: EvalContext<'narrow>,
  ) -> EvalState<'peripherals, 'narrow>
  where
    'context: 'narrow,
  {
    EvalState { context, ..*self }
  }
}

const fn literal_true() -> Expression {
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
  Serialize,
  Deserialize,
  schemars::JsonSchema,
  Debug,
  Clone,
  PartialEq,
  Eq,
  Default,
)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ThermalConfig {
  /// Report thermal performance degradation above this Celsius threshold.
  pub degradation_threshold_celsius: Option<u16>,
}

#[cfg(feature = "metrics")]
#[derive(
  Serialize, Deserialize, schemars::JsonSchema, Debug, Clone, PartialEq, Eq,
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

  /// Parses TOML without running static configuration checks.
  ///
  /// # Errors
  ///
  /// Returns a TOML error if the input is malformed or cannot be deserialized
  /// as a configuration for this build.
  pub fn parse(contents: &str) -> Result<Self, TomlError> {
    toml::from_str(contents)
  }

  /// Loads and verifies the config file, or the built-in default if no path
  /// is supplied. Rules are returned in increasing priority order.
  ///
  /// # Errors
  ///
  /// Returns an error if the file cannot be read, the TOML cannot be parsed,
  /// or static verification reports errors.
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
      path.map_or_else(
        || "failed to parse builtin default config, this is a bug".to_owned(),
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

  fn frequency_mhz(mhz: u32) -> cpu::frequency::Frequency {
    cpu::frequency::Frequency::from_mhz(f64::from(mhz))
      .expect("valid test frequency")
  }

  // Specific test case that would have crashed before the fix
  // Example: 5000 MHz * 0.65 = 3250.0 (no fractional part, but it's a float)
  // Example: 3333 MHz * 0.65 = 2166.45 (has fractional part)
  #[test]
  fn test_rounding() {
    let cpu = Arc::new(cpu::Cpu {
      number:              0,
      is_offline:          false,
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
      is_offline:          false,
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
