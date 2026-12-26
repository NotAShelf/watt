use std::{
  collections::{
    BTreeMap,
    HashSet,
  },
  fs as stdfs,
  io::ErrorKind,
  path::Path,
};

use misstep::{
  ResultExt as _,
  ensure,
};
use watt_platform::{
  cpu::{
    Cpu,
    CpuInventory,
  },
  disk::{
    Disk,
    DiskInventory,
    alpm_paths,
  },
  fs,
  gpu::{
    Gpu,
    GpuInventory,
  },
  power_supply::{
    PowerSupply,
    PowerSupplyInventory,
  },
  uncore::{
    Uncore,
    UncoreInventory,
  },
  usb::{
    UsbDevice,
    UsbInventory,
  },
};

use super::{
  DaemonConfig,
  Diagnostic,
  Expression,
  Rule,
  constant_frequency,
  constant_percentage,
  constant_unsigned_integer,
  constants,
};
use crate::CpusDelta;

impl DaemonConfig {
  /// Checks device selectors, control availability, and constant action values
  /// against this host.
  ///
  /// # Errors
  ///
  /// Returns an error if hardware discovery fails or is incomplete, or if
  /// no CPUs are discovered.
  pub fn verify_hardware(&self) -> misstep::Result<Vec<Diagnostic>> {
    let inventory =
      CpuInventory::scan().context("CPU hardware discovery failed")?;
    ensure!(
      !inventory.devices.is_empty(),
      "CPU hardware discovery found no CPUs"
    );
    ensure_complete("CPU", &inventory.failures)?;
    let power = PowerSupplyInventory::scan()
      .context("power-supply hardware discovery failed")?;
    ensure_complete("power-supply", &power.failures)?;
    Ok(
      self
        .verify_cpu_hardware(&inventory.devices)
        .into_iter()
        .chain(self.verify_platform_hardware())
        .chain(self.verify_disk_hardware()?)
        .chain(self.verify_usb_hardware()?)
        .chain(self.verify_gpu_hardware()?)
        .chain(self.verify_uncore_hardware()?)
        .chain(self.verify_audio_hardware())
        .chain(self.verify_vm_hardware())
        .chain(self.verify_power_hardware(&power.devices))
        .collect(),
    )
  }

  fn enabled_rules(&self) -> impl Iterator<Item = &Rule> {
    self
      .rules
      .iter()
      .filter(|rule| constants::boolean(&rule.condition) != Some(false))
  }

  fn verify_power_hardware(&self, supplies: &[PowerSupply]) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for rule in self.enabled_rules() {
      let Some(selected) = selected_power_supply_names(rule, supplies) else {
        continue;
      };
      for name in selected {
        let Some(supply) = supplies.iter().find(|supply| supply.name == name)
        else {
          let message = format!(
            "power supply {name:?} was not discovered; its controls are \
             unknown",
          );
          diagnostics.push(Diagnostic::warning(rule, "power.for", message));
          continue;
        };
        verify_charge_threshold_controls(rule, supply, &mut diagnostics);
      }
    }
    diagnostics
  }

  fn verify_platform_hardware(&self) -> Vec<Diagnostic> {
    let mut rules = self
      .enabled_rules()
      .filter(|rule| {
        active_action(rule.power.platform_profile.as_ref()).is_some()
      })
      .peekable();
    if rules.peek().is_none() {
      return Vec::new();
    }
    let current = fs::read("/sys/firmware/acpi/platform_profile");
    let available = PowerSupply::get_available_platform_profiles();
    let mut diagnostics = Vec::new();
    for rule in rules {
      let message = rule
        .power
        .platform_profile
        .as_ref()
        .and_then(constants::active_expression)
        .and_then(|expression| {
          match expression {
            Expression::FirstAvailablePlatformProfile { values } => {
              platform_alternatives_warning(&current, &available, values)
            },
            _ => {
              match constants::analyze(expression).ok()? {
                constants::Constant::String(value) => {
                  platform_profile_warning(&current, &available, value)
                },
                _ => None,
              }
            },
          }
        });
      if let Some(message) = message {
        diagnostics.push(Diagnostic::warning(
          rule,
          "power.platform-profile",
          message,
        ));
      }
    }
    diagnostics
  }

  fn verify_inventory_hardware<D>(
    &self,
    (label, field): (&str, &str),
    inventory: misstep::Result<fs::Inventory<D>>,
    selector: impl Fn(&Rule) -> Option<&Expression>,
    name: fn(&D) -> &str,
    mut on_rule: impl FnMut(&Rule, Option<&[D]>, &mut Vec<Diagnostic>),
    mut verify_device: impl FnMut(&Rule, &D, &mut Vec<Diagnostic>),
  ) -> misstep::Result<Vec<Diagnostic>> {
    let inventory = inventory
      .with_context(|| format!("{label} hardware discovery failed"))?;
    ensure_complete(label, &inventory.failures)?;
    let mut diagnostics = Vec::new();
    for rule in self.enabled_rules() {
      on_rule(rule, None, &mut diagnostics);
      let Some(selected) = selected_devices(
        rule,
        field,
        selector(rule),
        &inventory.devices,
        name,
        &mut diagnostics,
      ) else {
        continue;
      };
      on_rule(rule, Some(&inventory.devices), &mut diagnostics);
      for device in selected {
        verify_device(rule, device, &mut diagnostics);
      }
    }
    Ok(diagnostics)
  }

  fn verify_disk_hardware(&self) -> misstep::Result<Vec<Diagnostic>> {
    self.verify_inventory_hardware(
      ("disk", "disk.for"),
      DiskInventory::scan(),
      |rule| rule.disk.for_.as_ref(),
      |disk| &disk.name,
      |rule, devices, diagnostics| {
        if devices.is_none() {
          verify_alpm(rule, diagnostics);
        }
      },
      verify_disk_controls,
    )
  }

  fn verify_usb_hardware(&self) -> misstep::Result<Vec<Diagnostic>> {
    self.verify_inventory_hardware(
      ("USB", "usb.for"),
      UsbInventory::scan(),
      |rule| rule.usb.for_.as_ref(),
      |device| &device.name,
      |_, _, _| {},
      verify_usb_controls,
    )
  }

  fn verify_gpu_hardware(&self) -> misstep::Result<Vec<Diagnostic>> {
    self.verify_inventory_hardware(
      ("GPU", "gpu.for"),
      GpuInventory::scan(),
      |rule| rule.gpu.for_.as_ref(),
      |gpu| &gpu.name,
      |_, _, _| {},
      verify_gpu_controls,
    )
  }

  fn verify_uncore_hardware(&self) -> misstep::Result<Vec<Diagnostic>> {
    self.verify_inventory_hardware(
      ("uncore", "uncore.for"),
      UncoreInventory::scan(),
      |rule| rule.uncore.for_.as_ref(),
      |device| &device.name,
      |rule, devices, diagnostics| {
        let uncore = &rule.uncore;
        if devices.is_some_and(<[Uncore]>::is_empty)
          && (active_action(uncore.frequency_khz_minimum.as_ref()).is_some()
            || active_action(uncore.frequency_khz_maximum.as_ref()).is_some())
        {
          diagnostics.push(Diagnostic::warning(
            rule,
            "uncore.frequency-khz",
            "uncore frequency controls are unavailable on this host",
          ));
        }
      },
      verify_uncore_controls,
    )
  }

  fn verify_audio_hardware(&self) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for rule in self.enabled_rules() {
      for (field, parameter, expression) in [
        (
          "audio.timeout-seconds",
          "power_save",
          &rule.audio.timeout_seconds,
        ),
        (
          "audio.reset-controller",
          "power_save_controller",
          &rule.audio.reset_controller,
        ),
      ] {
        if active_action(expression.as_ref()).is_some() {
          verify_audio_control(rule, field, parameter, &mut diagnostics);
        }
      }
    }
    diagnostics
  }

  fn verify_vm_hardware(&self) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for rule in self.enabled_rules() {
      for (field, expression, control, peer) in [
        (
          "vm.dirty-bytes",
          &rule.vm.dirty_bytes,
          "dirty_bytes",
          "dirty_ratio",
        ),
        (
          "vm.dirty-background-bytes",
          &rule.vm.dirty_background_bytes,
          "dirty_background_bytes",
          "dirty_background_ratio",
        ),
        (
          "vm.dirty-ratio",
          &rule.vm.dirty_ratio,
          "dirty_ratio",
          "dirty_bytes",
        ),
        (
          "vm.dirty-background-ratio",
          &rule.vm.dirty_background_ratio,
          "dirty_background_ratio",
          "dirty_background_bytes",
        ),
      ] {
        if active_action(expression.as_ref()).is_none() {
          continue;
        }
        if let Some(message) = [control, peer].into_iter().find_map(|name| {
          let path = format!("/proc/sys/vm/{name}");
          control_read_warning(&fs::read(&path))
            .map(|message| format!("VM: {message} at {path}"))
        }) {
          diagnostics.push(Diagnostic::warning(rule, field, message));
        }
      }
      verify_hugepage_controls(rule, &mut diagnostics);
    }
    diagnostics
  }

  /// Checks CPU controls and bounds without evaluating dynamic expressions.
  fn verify_cpu_hardware(&self, cpus: &[Cpu]) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for rule in self.enabled_rules() {
      verify_cpu_global_controls(rule, cpus, &mut diagnostics);
      let Some(selected) = selected_cpu_numbers(rule, cpus) else {
        continue;
      };
      verify_policy_selection(rule, cpus, &selected, &mut diagnostics);
      for number in selected {
        let Some(cpu) = cpus.iter().find(|cpu| cpu.number == number) else {
          diagnostics.push(Diagnostic::warning(
            rule,
            "cpu.for",
            format!(
              "CPU {number} was not discovered; its controls are unknown"
            ),
          ));
          continue;
        };
        verify_control(
          rule,
          "cpu.online",
          &format!("CPU {number}"),
          cpu.online_path(),
          rule.cpu.online.as_ref(),
          &mut diagnostics,
        );
        if cpu.is_offline {
          continue;
        }
        verify_cpu_values(rule, cpu, &mut diagnostics);
        verify_cpu_frequencies(rule, cpu, &mut diagnostics);
        verify_control(
          rule,
          "cpu.pm-qos-resume-latency-us",
          &format!("CPU {number}"),
          format!(
            "/sys/devices/system/cpu/cpu{number}/power/\
             pm_qos_resume_latency_us"
          ),
          rule.cpu.pm_qos_resume_latency_us.as_ref(),
          &mut diagnostics,
        );
      }
    }
    diagnostics
  }
}

fn verify_audio_control(
  rule: &Rule,
  field: &str,
  parameter: &str,
  diagnostics: &mut Vec<Diagnostic>,
) {
  let mut found = false;
  for module in ["snd_hda_intel", "snd_ac97_codec"] {
    let path = format!("/sys/module/{module}/parameters/{parameter}");
    match fs::read(&path) {
      Ok(None) => {},
      Ok(Some(_)) => found = true,
      Err(error) => {
        found = true;
        diagnostics.push(Diagnostic::warning(
          rule,
          field,
          format!("audio control is unknown at {path}: {error}"),
        ));
      },
    }
  }
  if !found {
    diagnostics.push(Diagnostic::warning(
      rule,
      field,
      "audio control is unavailable on this host",
    ));
  }
}

fn verify_hugepage_controls(rule: &Rule, diagnostics: &mut Vec<Diagnostic>) {
  if active_action(rule.vm.transparent_hugepages.as_ref()).is_none()
    && active_action(rule.vm.transparent_hugepage_defrag.as_ref()).is_none()
  {
    return;
  }
  let root = if fs::exists("/sys/kernel/mm/transparent_hugepage") {
    "/sys/kernel/mm/transparent_hugepage"
  } else {
    "/sys/kernel/mm/redhat_transparent_hugepage"
  };
  for (field, expression, control) in [
    (
      "vm.transparent-hugepages",
      &rule.vm.transparent_hugepages,
      "enabled",
    ),
    (
      "vm.transparent-hugepage-defrag",
      &rule.vm.transparent_hugepage_defrag,
      "defrag",
    ),
  ] {
    verify_control(
      rule,
      field,
      "VM",
      format!("{root}/{control}"),
      expression.as_ref(),
      diagnostics,
    );
  }
}

fn verify_cpu_global_controls(
  rule: &Rule,
  cpus: &[Cpu],
  diagnostics: &mut Vec<Diagnostic>,
) {
  for (field, expression, control) in [
    (
      "cpu.pstate-min-performance-percent",
      &rule.cpu.pstate_min_performance_percent,
      "min_perf_pct",
    ),
    (
      "cpu.pstate-max-performance-percent",
      &rule.cpu.pstate_max_performance_percent,
      "max_perf_pct",
    ),
  ] {
    verify_control(
      rule,
      field,
      "Intel P-State",
      format!("/sys/devices/system/cpu/intel_pstate/{control}"),
      expression.as_ref(),
      diagnostics,
    );
  }
  if active_action(rule.cpu.turbo.as_ref()).is_some() {
    let message = match Cpu::turbo(cpus.iter()) {
      Ok(Some(_)) => None,
      Ok(None) => Some("CPU turbo control is unavailable".into()),
      Err(error) => Some(format!("CPU turbo state is unknown: {error}")),
    };
    if let Some(message) = message {
      diagnostics.push(Diagnostic::warning(rule, "cpu.turbo", message));
    }
  }
  if active_action(rule.cpu.dma_latency_us.as_ref()).is_some() {
    let message = match stdfs::metadata(fs::path("/dev/cpu_dma_latency")) {
      Ok(_) => None,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        Some("DMA latency control is unavailable".into())
      },
      Err(error) => {
        Some(format!("DMA latency control support is unknown: {error}"))
      },
    };
    if let Some(message) = message {
      diagnostics.push(Diagnostic::warning(
        rule,
        "cpu.dma-latency-us",
        message,
      ));
    }
  }
}

fn ensure_complete(
  subsystem: &str,
  failures: &[String],
) -> misstep::Result<()> {
  ensure!(
    failures.is_empty(),
    "{subsystem} hardware discovery is incomplete: {}",
    failures.join("; ")
  );
  Ok(())
}

/// Returns the devices a constant selector picks, in discovery order, and
/// warns about selected names that were not discovered. Returns `None` when
/// the selector is not constant.
fn selected_devices<'a, D>(
  rule: &Rule,
  field: &str,
  selector: Option<&Expression>,
  devices: &'a [D],
  name: fn(&D) -> &str,
  diagnostics: &mut Vec<Diagnostic>,
) -> Option<Vec<&'a D>> {
  let Some(selector) = selector else {
    return Some(devices.iter().collect());
  };
  let names = constants::strings(selector)?;
  let selected: HashSet<_> = names.into_iter().collect();
  let available: HashSet<_> = devices.iter().map(name).collect();
  for missing in selected.difference(&available) {
    diagnostics.push(Diagnostic::warning(
      rule,
      field,
      format!(
        "device {missing:?} was not discovered; its controls are unknown"
      ),
    ));
  }
  Some(
    devices
      .iter()
      .filter(|device| selected.contains(name(device)))
      .collect(),
  )
}

fn active_action(expression: Option<&Expression>) -> Option<&Expression> {
  expression.filter(|expression| {
    !matches!(
      constants::analyze(expression),
      Ok(constants::Constant::Unset)
    )
  })
}

fn verify_control(
  rule: &Rule,
  field: &str,
  name: &str,
  path: impl AsRef<Path>,
  expression: Option<&Expression>,
  diagnostics: &mut Vec<Diagnostic>,
) {
  if active_action(expression).is_none() {
    return;
  }
  if let Some(message) = control_read_warning(&fs::read(path.as_ref())) {
    diagnostics.push(Diagnostic::warning(
      rule,
      field,
      format!("{name}: {message} at {}", path.as_ref().display()),
    ));
  }
}

fn control_read_warning(
  value: &misstep::Result<Option<String>>,
) -> Option<String> {
  match value {
    Ok(Some(_)) => None,
    Ok(None) => Some("control is unavailable".into()),
    Err(error) => {
      Some(format!(
        "control support is unknown because it is unreadable: {error}"
      ))
    },
  }
}

fn verify_disk_controls(
  rule: &Rule,
  disk: &Disk,
  diagnostics: &mut Vec<Diagnostic>,
) {
  verify_control(
    rule,
    "disk.readahead-kib",
    &disk.name,
    disk.path.join("queue/read_ahead_kb"),
    rule.disk.readahead_kib.as_ref(),
    diagnostics,
  );
  if let Some(expression) = active_action(rule.disk.scheduler.as_ref()) {
    verify_scheduler(rule, disk, expression, diagnostics);
  }
  for (field, expression) in [
    ("disk.apm", &rule.disk.apm),
    ("disk.spindown", &rule.disk.spindown),
  ] {
    if active_action(expression.as_ref()).is_none() {
      continue;
    }
    let message = if fs::exists(format!("/dev/{}", disk.name)) {
      "ATA control support is unknown without querying the device; application \
       requires hdparm"
    } else {
      "device node is unavailable"
    };
    diagnostics.push(Diagnostic::warning(
      rule,
      field,
      format!("disk {:?}: {message}", disk.name),
    ));
  }
}

fn verify_scheduler(
  rule: &Rule,
  disk: &Disk,
  expression: &Expression,
  diagnostics: &mut Vec<Diagnostic>,
) {
  let current = fs::read(disk.path.join("queue/scheduler"));
  let message = control_read_warning(&current).or_else(|| {
    let constants::Constant::String(value) =
      constants::analyze(expression).ok()?
    else {
      return None;
    };
    let available = current.as_ref().ok()?.as_ref()?;
    if available.trim().is_empty() {
      return Some("supported schedulers are unknown".into());
    }
    (!available
      .split_whitespace()
      .any(|item| item.trim_matches(['[', ']']) == value))
    .then(|| format!("scheduler {value:?} is unsupported"))
  });
  if let Some(message) = message {
    diagnostics.push(Diagnostic::warning(
      rule,
      "disk.scheduler",
      format!("{}: {message}", disk.name),
    ));
  }
}

fn verify_usb_controls(
  rule: &Rule,
  device: &UsbDevice,
  diagnostics: &mut Vec<Diagnostic>,
) {
  for (field, expression, control) in [
    ("usb.autosuspend", &rule.usb.autosuspend, "power/control"),
    (
      "usb.autosuspend-delay-seconds",
      &rule.usb.autosuspend_delay_seconds,
      "power/autosuspend_delay_ms",
    ),
  ] {
    verify_control(
      rule,
      field,
      &device.name,
      device.path.join(control),
      expression.as_ref(),
      diagnostics,
    );
  }
}

fn verify_gpu_controls(
  rule: &Rule,
  gpu: &Gpu,
  diagnostics: &mut Vec<Diagnostic>,
) {
  let panels = gpu.panel_power_savings_paths();
  if panels.is_empty()
    && active_action(rule.gpu.panel_power_savings.as_ref()).is_some()
  {
    diagnostics.push(Diagnostic::warning(
      rule,
      "gpu.panel-power-savings",
      format!(
        "GPU {:?}: control is unavailable on its eDP connectors",
        gpu.name
      ),
    ));
  }
  for path in panels {
    verify_control(
      rule,
      "gpu.panel-power-savings",
      &gpu.name,
      path,
      rule.gpu.panel_power_savings.as_ref(),
      diagnostics,
    );
  }
  let Some(expression) = active_action(rule.gpu.radeon_powersave.as_ref())
  else {
    return;
  };
  let Some(root) = gpu.radeon_control_root() else {
    diagnostics.push(Diagnostic::warning(
      rule,
      "gpu.radeon-powersave",
      format!("GPU {:?}: Radeon power controls are unavailable", gpu.name),
    ));
    return;
  };
  let verify = |control, diagnostics: &mut Vec<Diagnostic>| {
    verify_control(
      rule,
      "gpu.radeon-powersave",
      &gpu.name,
      root.join(control),
      rule.gpu.radeon_powersave.as_ref(),
      diagnostics,
    );
  };
  verify("power_method", diagnostics);
  let Ok(constants::Constant::String(value)) = constants::analyze(expression)
  else {
    return;
  };
  match value {
    "default" | "auto" | "low" | "mid" | "high" => {
      verify("power_profile", diagnostics);
    },
    "dpm-battery" | "dpm-balanced" | "dpm-performance" => {
      verify("power_dpm_state", diagnostics);
    },
    "dynpm" => {},
    _ => {
      diagnostics.push(Diagnostic::warning(
        rule,
        "gpu.radeon-powersave",
        format!("Radeon power mode {value:?} is unsupported"),
      ));
    },
  }
}

fn verify_uncore_controls(
  rule: &Rule,
  device: &Uncore,
  diagnostics: &mut Vec<Diagnostic>,
) {
  for (field, expression, control) in [
    (
      "uncore.frequency-khz-minimum",
      &rule.uncore.frequency_khz_minimum,
      "min_freq_khz",
    ),
    (
      "uncore.frequency-khz-maximum",
      &rule.uncore.frequency_khz_maximum,
      "max_freq_khz",
    ),
  ] {
    verify_control(
      rule,
      field,
      &device.name,
      device.path.join(control),
      expression.as_ref(),
      diagnostics,
    );
    if let Ok(Some(value)) = constant_unsigned_integer(expression.as_ref())
      && !(device.initial_min_khz..=device.initial_max_khz).contains(&value)
    {
      diagnostics.push(Diagnostic::warning(
        rule,
        field,
        format!(
          "uncore {:?}: {value} kHz is outside hardware bounds {}..={} kHz",
          device.name, device.initial_min_khz, device.initial_max_khz
        ),
      ));
    }
  }
}

fn verify_alpm(rule: &Rule, diagnostics: &mut Vec<Diagnostic>) {
  if active_action(rule.disk.alpm.as_ref()).is_none() {
    return;
  }
  match alpm_paths() {
    Ok(paths) if paths.is_empty() => {
      diagnostics.push(Diagnostic::warning(
        rule,
        "disk.alpm",
        "SATA link-power controls are unavailable",
      ));
    },
    Ok(paths) => {
      for path in paths {
        verify_control(
          rule,
          "disk.alpm",
          "SATA host",
          path,
          rule.disk.alpm.as_ref(),
          diagnostics,
        );
      }
    },
    Err(error) => {
      diagnostics.push(Diagnostic::warning(
        rule,
        "disk.alpm",
        format!("SATA link-power controls are unknown: {error}"),
      ));
    },
  }
}

fn selected_power_supply_names<'a>(
  rule: &'a Rule,
  supplies: &'a [PowerSupply],
) -> Option<Vec<&'a str>> {
  let mut names = match &rule.power.for_ {
    None => supplies.iter().map(|supply| supply.name.as_str()).collect(),
    Some(expression) => constants::strings(expression)?,
  };
  names.sort_unstable();
  names.dedup();
  Some(names)
}

fn verify_charge_threshold_controls(
  rule: &Rule,
  supply: &PowerSupply,
  diagnostics: &mut Vec<Diagnostic>,
) {
  for (field, expression, available) in [
    (
      "power.charge-threshold-start",
      &rule.power.charge_threshold_start,
      supply.charge_threshold_path_start().is_some(),
    ),
    (
      "power.charge-threshold-end",
      &rule.power.charge_threshold_end,
      supply.charge_threshold_path_end().is_some(),
    ),
  ] {
    if !available
      && matches!(constant_percentage(expression.as_ref()), Ok(Some(_)))
    {
      diagnostics.push(Diagnostic::warning(
        rule,
        field,
        format!(
          "power supply {:?}: charge-threshold control is unavailable",
          supply.name,
        ),
      ));
    }
  }
}

fn platform_warning(
  current: &misstep::Result<Option<String>>,
  available: &misstep::Result<Vec<String>>,
  check: impl FnOnce(Option<&str>, &[String]) -> Option<String>,
) -> Option<String> {
  match (current, available) {
    (Ok(None), _) => check(None, &[]),
    (Err(error), _) => {
      Some(format!("current platform profile is unknown: {error}"))
    },
    (_, Err(error)) => {
      Some(format!("supported platform profiles are unknown: {error}"))
    },
    (Ok(current), Ok(available)) => check(current.as_deref(), available),
  }
}

fn platform_profile_warning(
  current: &misstep::Result<Option<String>>,
  available: &misstep::Result<Vec<String>>,
  value: &str,
) -> Option<String> {
  platform_warning(current, available, |current, available| {
    control_warning(current, available, value)
  })
}

fn platform_alternatives_warning(
  current: &misstep::Result<Option<String>>,
  available: &misstep::Result<Vec<String>>,
  values: &[Expression],
) -> Option<String> {
  let candidates = literal_strings(values)?;
  (!candidates.is_empty()).then(|| {
    platform_warning(current, available, |current, available| {
      unavailable_alternatives_warning(&candidates, current, available)
    })
  })?
}

fn selected_cpu_numbers(rule: &Rule, cpus: &[Cpu]) -> Option<Vec<u32>> {
  let mut numbers = match &rule.cpu.for_ {
    None => cpus.iter().map(|cpu| cpu.number).collect(),
    Some(expression) => {
      let constants::Constant::List(values) =
        constants::analyze(expression).ok()?
      else {
        return None;
      };
      values
        .into_iter()
        .map(|value| {
          match value {
            constants::Constant::Number(value) => {
              CpusDelta::cpu_number(Expression::Number(value)).ok()
            },
            _ => None,
          }
        })
        .collect::<Option<Vec<_>>>()?
    },
  };
  numbers.sort_unstable();
  numbers.dedup();
  Some(numbers)
}

fn verify_policy_selection(
  rule: &Rule,
  cpus: &[Cpu],
  selected: &[u32],
  diagnostics: &mut Vec<Diagnostic>,
) {
  if rule.cpu.for_.is_none()
    || ![
      &rule.cpu.governor,
      &rule.cpu.energy_performance_preference,
      &rule.cpu.frequency_mhz_minimum,
      &rule.cpu.frequency_mhz_maximum,
    ]
    .iter()
    .any(|setting| active_action(setting.as_ref()).is_some())
  {
    return;
  }
  let policies: BTreeMap<_, _> = cpus
    .iter()
    .filter(|cpu| selected.binary_search(&cpu.number).is_ok())
    .filter_map(|cpu| cpu.policy.as_ref())
    .map(|policy| (&policy.path, policy))
    .collect();
  for policy in policies.into_values() {
    let omitted: Vec<_> = policy
      .related_cpus
      .iter()
      .filter(|number| selected.binary_search(number).is_err())
      .collect();
    if !omitted.is_empty() {
      diagnostics.push(Diagnostic::warning(
        rule,
        "cpu.for",
        format!(
          "{} also affects CPUs {omitted:?} outside cpu.for",
          policy.name
        ),
      ));
    }
  }
}

fn verify_cpu_values(
  rule: &Rule,
  cpu: &Cpu,
  diagnostics: &mut Vec<Diagnostic>,
) {
  for (field, expression) in [
    ("cpu.governor", &rule.cpu.governor),
    (
      "cpu.energy-performance-preference",
      &rule.cpu.energy_performance_preference,
    ),
    ("cpu.energy-perf-bias", &rule.cpu.energy_perf_bias),
  ] {
    let Some(expression) = expression else {
      continue;
    };
    let message = match constants::analyze(expression) {
      Ok(constants::Constant::String(value)) => {
        cpu_value_warning(cpu, field, value)
      },
      Ok(constants::Constant::Number(value))
        if field == "cpu.energy-performance-preference" =>
      {
        numeric_epp_warning(cpu, &value.to_string())
      },
      _ => alternatives_warning(cpu, field, expression),
    };
    if let Some(message) = message {
      diagnostics.push(Diagnostic::warning(
        rule,
        field,
        format!("CPU {}: {message}", cpu.number),
      ));
    }
  }
}

fn cpu_value_warning(cpu: &Cpu, field: &str, value: &str) -> Option<String> {
  let (current, available) = match field {
    "cpu.governor" => (&cpu.governor, &cpu.available_governors),
    "cpu.energy-performance-preference" if value.parse::<u16>().is_ok() => {
      return numeric_epp_warning(cpu, value);
    },
    "cpu.energy-performance-preference" => (&cpu.epp, &cpu.available_epps),
    "cpu.energy-perf-bias" => (&cpu.epb, &cpu.available_epbs),
    #[expect(
      clippy::unreachable,
      reason = "The caller supplies one of these three CPU control fields"
    )]
    _ => unreachable!("unknown CPU control {field}"),
  };
  control_warning(current.as_deref(), available, value)
}

fn control_warning(
  current: Option<&str>,
  available: &[String],
  value: &str,
) -> Option<String> {
  if current.is_none() {
    Some("control is unavailable".into())
  } else if available.is_empty() {
    Some("supported values are unknown".into())
  } else if !available.iter().any(|candidate| candidate == value) {
    Some(format!("value {value:?} is unsupported"))
  } else {
    None
  }
}

fn numeric_epp_warning(cpu: &Cpu, value: &str) -> Option<String> {
  if cpu.epp.is_none() {
    return Some("control is unavailable".into());
  }
  cpu.validate_epp(value).err().map(|error| error.to_string())
}

// Fallback operators select from their source capability list, but the result
// must still be valid for the action receiving it.
fn alternatives_warning(
  cpu: &Cpu,
  field: &str,
  expression: &Expression,
) -> Option<String> {
  let (values, current, available) =
    match constants::active_expression(expression)? {
      Expression::FirstAvailableGovernor { values } => {
        (values, &cpu.governor, &cpu.available_governors)
      },
      Expression::FirstAvailableEnergyPerformancePreference { values } => {
        (values, &cpu.epp, &cpu.available_epps)
      },
      Expression::FirstAvailableEnergyPerfBias { values } => {
        (values, &cpu.epb, &cpu.available_epbs)
      },
      _ => return None,
    };
  let candidates = literal_strings(values)?;
  candidates
    .iter()
    .find(|value| available.iter().any(|item| item == *value))
    .map_or_else(
      || {
        unavailable_alternatives_warning(
          &candidates,
          current.as_deref(),
          available,
        )
      },
      |value| cpu_value_warning(cpu, field, value),
    )
}

fn literal_strings(values: &[Expression]) -> Option<Vec<&str>> {
  values
    .iter()
    .map(|value| {
      match constants::analyze(value).ok()? {
        constants::Constant::String(value) => Some(value),
        _ => None,
      }
    })
    .collect()
}

fn unavailable_alternatives_warning(
  candidates: &[&str],
  current: Option<&str>,
  available: &[String],
) -> Option<String> {
  if candidates.is_empty()
    || candidates
      .iter()
      .any(|value| available.iter().any(|item| item == value))
  {
    None
  } else if current.is_none() {
    Some("control is unavailable; setting is skipped".into())
  } else if available.is_empty() {
    Some("supported values are unknown; setting is skipped".into())
  } else {
    Some(
      "none of the ordered alternatives are available; setting is skipped"
        .into(),
    )
  }
}

fn verify_cpu_frequencies(
  rule: &Rule,
  cpu: &Cpu,
  diagnostics: &mut Vec<Diagnostic>,
) {
  for (field, expression) in [
    ("cpu.frequency-mhz-minimum", &rule.cpu.frequency_mhz_minimum),
    ("cpu.frequency-mhz-maximum", &rule.cpu.frequency_mhz_maximum),
  ] {
    let Ok(Some(value)) = constant_frequency(expression.as_ref()) else {
      continue;
    };
    let message = match (
      cpu.frequency_control,
      cpu.frequency_minimum,
      cpu.frequency_maximum,
    ) {
      (false, ..) => Some("frequency control is unavailable".into()),
      (true, Some(minimum), Some(maximum))
        if value < minimum || value > maximum =>
      {
        Some(format!(
          "{value} is outside hardware bounds {minimum}..={maximum}"
        ))
      },
      (true, Some(_), Some(_)) => None,
      _ => Some("hardware frequency bounds are unknown".into()),
    };
    if let Some(message) = message {
      diagnostics.push(Diagnostic::warning(
        rule,
        field,
        format!("CPU {}: {message}", cpu.number),
      ));
    }
  }
}

#[cfg(test)] mod tests;
